//! The v1 light-client routes.
//!
//! Leaf proofs are built as main's API builds them: a new-protocol leaf with the Certificate2 of
//! the earliest block after it that one decided directly, a legacy leaf with the leaves after it,
//! or either up to a finalized height the client names. Header proofs are assembled from the
//! block tree frontiers the store keeps after each height. Payload and namespace proofs are cut
//! from whole blocks. Stake table events come from the store, which keeps them only after its
//! checkpoint.

use std::{cmp::Ordering, collections::HashMap, ops::Range, sync::Arc};

use anyhow::{Context, anyhow, ensure};
use committable::{Commitment, Committable};
use espresso_api::{
    error::AvailabilityError,
    v1::{HeaderQuery, LeafQuery, LightClientApi},
};
use espresso_types::{
    BlockMerkleTree, Header, NamespaceId, NsProof, SeqTypes, v0_3::StakeTableEvent,
};
use futures::stream::{self, BoxStream, StreamExt};
use hotshot_query_service_types::{HeightIndexed, availability::LeafQueryData};
use hotshot_types::{
    data::BlockNumber, simple_certificate::QuorumCertificate2, utils::root_block_in_epoch,
};
use jf_merkle_tree_compat::{
    DigestAlgorithm, MerkleTreeScheme,
    internal::MerkleNode,
    prelude::{Sha3Digest, Sha3Node},
};
use light_client::{
    client::NAMESPACES_PARAM_TAG,
    consensus::{
        header::HeaderProof, leaf::LeafProof, namespace::NamespaceProof, payload::PayloadProof,
    },
};
use store_api::{BlocksFrontier, Lookup};
use tagged_base64::TaggedBase64;
use tonic::Status;
use versions::NEW_PROTOCOL_VERSION;

use super::{V1, enforce_range, error, not_served, validate_ranges};
use crate::{
    availability::{LARGE_RANGE_LIMIT, SMALL_RANGE_LIMIT},
    reader::{Reader, Wait},
    request::{BlockKey, parse},
};

/// The most leaves a leaf proof spans, as in main's API.
const CHAIN_LIMIT: u64 = SMALL_RANGE_LIMIT;

/// The most stake table events read from the store at a time.
const EVENTS_PAGE: usize = 1000;

/// How many children a node of the block tree has.
const ARITY: u64 = BlockMerkleTree::ARITY as u64;

/// A node of the block tree, as a path holds it.
type BlockMerkleNode = MerkleNode<Commitment<Header>, u64, Sha3Node>;

#[tonic::async_trait]
impl LightClientApi for V1 {
    /// A finalized height within [`CHAIN_LIMIT`] leaves is honoured unless a new-protocol leaf
    /// has a Certificate2 closer than it, as in main's API.
    async fn get_leaf_proof(
        &self,
        query: LeafQuery,
        finalized: Option<u64>,
    ) -> anyhow::Result<LeafProof> {
        let key = match query {
            LeafQuery::Height(height) => BlockKey::Height(height),
            LeafQuery::Hash(hash) => BlockKey::Leaf(parse(&hash, "hash").map_err(error)?),
            LeafQuery::BlockHash(hash) => {
                BlockKey::Header(parse(&hash, "block hash").map_err(error)?)
            },
            LeafQuery::PayloadHash(hash) => {
                BlockKey::Payload(parse(&hash, "payload hash").map_err(error)?)
            },
        };
        let reader = &self.0.reader;
        let height = reader.height(&key).await.map_err(error)?;
        let leaf = reader.leaf(height, Wait::Briefly).await.map_err(error)?;
        let new_protocol = leaf.header().version() >= NEW_PROTOCOL_VERSION;
        let mut hint =
            finalized.filter(|finalized| finalized.saturating_sub(height) <= CHAIN_LIMIT);
        // A failed read counts as no Certificate2, as in main's API: it only chooses how to prove.
        let earliest = Lookup::Cert2From(BlockNumber::new(height));
        if let Some(finalized) = hint
            && new_protocol
            && let Ok(Some(decided)) = self.0.reader.store().height_of(&earliest).await
            && decided.u64() + 1 < finalized
        {
            hint = None;
        }
        match hint {
            Some(finalized) => self.proof_to_finalized(leaf, finalized).await,
            None if new_protocol => {
                let mut proof = LeafProof::default();
                let qc = leaf.qc().clone();
                self.complete_with_cert2(&mut proof, leaf, qc, CHAIN_LIMIT)
                    .await?;
                Ok(proof)
            },
            None => self.proof_by_leaf_chain(leaf).await,
        }
    }

    /// Assembled from the frontiers the store keeps, and checked against the root's header.
    async fn get_header_proof(
        &self,
        root: u64,
        requested: HeaderQuery,
    ) -> anyhow::Result<HeaderProof> {
        let key = match requested {
            HeaderQuery::Height(height) => BlockKey::Height(height),
            HeaderQuery::Hash(hash) => BlockKey::Header(parse(&hash, "hash").map_err(error)?),
            HeaderQuery::PayloadHash(hash) => {
                BlockKey::Payload(parse(&hash, "payload hash").map_err(error)?)
            },
        };
        let reader = &self.0.reader;
        let height = reader.height(&key).await.map_err(error)?;
        let item = reader.item(height, Wait::Briefly).await.map_err(error)?;
        if height >= root {
            let message = format!("height ({height}) must be less than root ({root})");
            return Err(AvailabilityError::BadRequest(message).into());
        }
        let root_item = reader.item(root, Wait::Briefly).await.map_err(error)?;
        let path = self.block_path(root, height).await?;
        let proof = HeaderProof::new(item.proposal.block_header().clone(), path);
        let commitment = root_item.proposal.block_header().block_merkle_tree_root();
        proof
            .verify_ref(commitment)
            .with_context(|| format!("the path to {height} does not match root {root}"))?;
        Ok(proof)
    }

    /// The events between the L1 blocks the roots of `epoch - 3` and `epoch - 2` finalized, as in
    /// main's API. Those before the store's checkpoint are gone.
    async fn get_light_client_stake_table(
        &self,
        epoch: u64,
    ) -> anyhow::Result<Vec<StakeTableEvent>> {
        let compat = self.0.compat.as_ref().ok_or_else(|| {
            not_served("the light client stake table without the genesis file's configuration")
        })?;
        let epoch_height = compat.epoch_height();
        ensure!(epoch_height > 0, "the chain has no epochs");
        let first = compat.first_epoch();
        if epoch < first + 2 {
            let message = format!("epoch must be at least {}", first + 2);
            return Err(AvailabilityError::BadRequest(message).into());
        }
        let to = self
            .l1_finalized(root_block_in_epoch(epoch - 2, epoch_height))
            .await?;
        let from = match epoch >= first + 3 {
            true => {
                let root = root_block_in_epoch(epoch - 3, epoch_height);
                self.l1_finalized(root).await? + 1
            },
            false => 0,
        };
        let events = self.events(from, to).await?;
        // Checked after the read: a checkpoint that moved past `from` meanwhile deleted events.
        let store = self.0.reader.store();
        if let Some(checkpoint) = store.checkpoint().await?
            && from <= checkpoint.l1_block
        {
            let message = format!(
                "the store keeps the stake table events after L1 block {} only",
                checkpoint.l1_block
            );
            return Err(AvailabilityError::Pruned(message).into());
        }
        Ok(events)
    }

    async fn get_payload_proof(&self, height: u64) -> anyhow::Result<PayloadProof> {
        payload_proof(&self.0.reader, height).await.map_err(error)
    }

    async fn get_payload_proof_range(
        &self,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Vec<PayloadProof>> {
        let range = enforce_range(start as usize, end as usize, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], LARGE_RANGE_LIMIT, |reader, height| async move {
                payload_proof(&reader, height).await
            })
            .await
            .map_err(error)
    }

    async fn get_payload_proof_ranges(
        &self,
        ranges: Vec<Range<u64>>,
    ) -> anyhow::Result<Vec<PayloadProof>> {
        let ranges = validate_ranges(ranges, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges(ranges, LARGE_RANGE_LIMIT, |reader, height| async move {
                payload_proof(&reader, height).await
            })
            .await
            .map_err(error)
    }

    async fn get_lc_namespace_proof(
        &self,
        height: u64,
        namespace: u64,
    ) -> anyhow::Result<NamespaceProof> {
        let end = height
            .checked_add(1)
            .ok_or_else(|| AvailabilityError::NotFound(format!("no block at height {height}")))?;
        let mut proofs = self.namespace_proofs(height, end, &[namespace]).await?;
        let mut proofs = proofs.pop().context("no proofs of a single height")?;
        Ok(proofs
            .remove(&namespace)
            .unwrap_or_else(NamespaceProof::not_present))
    }

    async fn get_lc_namespace_proof_range(
        &self,
        start: u64,
        end: u64,
        namespace: u64,
    ) -> anyhow::Result<Vec<NamespaceProof>> {
        let proofs = self.namespace_proofs(start, end, &[namespace]).await?;
        Ok(proofs
            .into_iter()
            .map(|mut proofs| {
                proofs
                    .remove(&namespace)
                    .unwrap_or_else(NamespaceProof::not_present)
            })
            .collect())
    }

    /// `namespaces` is tagged base64, tagged `NS`, of a JSON list of namespaces, as main's light
    /// client sends it.
    async fn get_lc_namespaces_proof_range(
        &self,
        start: u64,
        end: u64,
        namespaces: String,
    ) -> anyhow::Result<Vec<HashMap<u64, NamespaceProof>>> {
        let bad_request =
            |message: String| anyhow::Error::from(AvailabilityError::BadRequest(message));
        let encoded: TaggedBase64 = namespaces
            .parse()
            .map_err(|err| bad_request(format!("invalid namespaces parameter: {err}")))?;
        if encoded.tag() != NAMESPACES_PARAM_TAG {
            return Err(bad_request(format!(
                "invalid namespaces parameter tag: expected {NAMESPACES_PARAM_TAG}, got {}",
                encoded.tag()
            )));
        }
        let namespaces: Vec<u64> = serde_json::from_slice(&encoded.value())
            .map_err(|err| bad_request(format!("invalid namespaces parameter: {err}")))?;
        self.namespace_proofs(start, end, &namespaces).await
    }
}

impl V1 {
    /// The proof of `leaf`, a legacy leaf, by the leaves after it.
    ///
    /// The chain switches to the Certificate2 rule at the first new-protocol leaf, since the
    /// legacy commit rule cannot end a chain of those.
    async fn proof_by_leaf_chain(
        &self,
        leaf: LeafQueryData<SeqTypes>,
    ) -> anyhow::Result<LeafProof> {
        let height = leaf.height();
        let newest = self
            .0
            .reader
            .newest()
            .await
            .map_err(error)?
            .unwrap_or(height);
        let qc = leaf.qc().clone();
        let mut proof = LeafProof::default();
        proof.push(leaf);
        let mut remaining = CHAIN_LIMIT;
        let mut leaves = self.leaves(height + 1..newest + 1);
        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.map_err(error)?;
            remaining = remaining.checked_sub(1).ok_or_else(|| {
                let message = format!(
                    "no finality proof found within {CHAIN_LIMIT} leaves of requested leaf \
                     {height}"
                );
                AvailabilityError::NotFound(message)
            })?;
            if leaf.header().version() >= NEW_PROTOCOL_VERSION {
                self.complete_with_cert2(&mut proof, leaf, qc, remaining)
                    .await?;
                return Ok(proof);
            }
            if proof.push(leaf) {
                return Ok(proof);
            }
        }
        Err(AvailabilityError::NotFound("not enough leaves to prove finality".into()).into())
    }

    /// Extends `proof` from `leaf` to the block the earliest stored Certificate2 after it decided
    /// directly, by at most `limit` leaves.
    ///
    /// A block decided indirectly has no Certificate2 of its own: the chain to the directly
    /// decided one proves it. Unlike main's API, a missing Certificate2 is not asked of peers here;
    /// repair fills it.
    async fn complete_with_cert2(
        &self,
        proof: &mut LeafProof,
        leaf: LeafQueryData<SeqTypes>,
        qc: QuorumCertificate2<SeqTypes>,
        limit: u64,
    ) -> anyhow::Result<()> {
        let start = leaf.height();
        let start_commit = leaf.leaf().commit();
        if proof.push(leaf) {
            return Ok(());
        }
        let store = self.0.reader.store();
        let earliest = store
            .height_of(&Lookup::Cert2From(BlockNumber::new(start)))
            .await?
            .map(|height| height.u64());
        let Some(decided) = earliest.filter(|&decided| decided <= start + limit) else {
            let message = match earliest {
                None => format!("no cert2 finality proof available at or after height {start}"),
                Some(height) => format!(
                    "earliest cert2 finality proof (height {height}) is more than {limit} leaves \
                     past height {start}"
                ),
            };
            return Err(AvailabilityError::NotFound(message).into());
        };
        let cert2 = store
            .cert2(BlockNumber::new(decided))
            .await?
            .ok_or_else(|| {
                AvailabilityError::NotFound(format!("no Certificate2 of height {decided}"))
            })?;
        let mismatch = || anyhow!("stored cert2 does not finalize the expected leaf");
        if decided == start {
            ensure!(start_commit == cert2.data.leaf_commit, mismatch());
            proof.add_certificate(Arc::new(cert2), qc);
            return Ok(());
        }
        let mut leaves = self.leaves(start + 1..decided + 1);
        while let Some(leaf) = leaves.next().await {
            let leaf = leaf.map_err(error)?;
            if leaf.height() == decided {
                ensure!(leaf.leaf().commit() == cert2.data.leaf_commit, mismatch());
                if !proof.push(leaf) {
                    proof.add_certificate(Arc::new(cert2), qc);
                }
                return Ok(());
            }
            if proof.push(leaf) {
                return Ok(());
            }
        }
        Err(AvailabilityError::NotFound("missing cert2 leaf".into()).into())
    }

    /// The proof of `leaf` by the leaves up to the block of height `finalized`, which the client
    /// knows to be finalized.
    async fn proof_to_finalized(
        &self,
        leaf: LeafQueryData<SeqTypes>,
        finalized: u64,
    ) -> anyhow::Result<LeafProof> {
        let height = leaf.height();
        if finalized <= height {
            let message = format!(
                "finalized leaf height ({finalized}) must be greater than requested ({height})"
            );
            return Err(AvailabilityError::BadRequest(message).into());
        }
        let mut proof = LeafProof::default();
        proof.push(leaf);
        let mut leaves = self.leaves(height + 1..finalized);
        while let Some(leaf) = leaves.next().await {
            if proof.push(leaf.map_err(error)?) {
                break;
            }
        }
        Ok(proof)
    }

    /// The leaves of `heights`, in order, each read with the records after it read ahead.
    fn leaves(
        &self,
        heights: Range<u64>,
    ) -> BoxStream<'static, Result<LeafQueryData<SeqTypes>, Status>> {
        let end = heights.end;
        let reader = self.0.reader.clone();
        stream::unfold((reader, heights), move |(reader, mut heights)| async move {
            let height = heights.next()?;
            let reader = reader.read_ahead(height..end).await;
            let leaf = reader.leaf(height, Wait::Briefly).await;
            Some((leaf, (reader, heights)))
        })
        .boxed()
    }

    /// The path to leaf `height` in the block tree of the first `leaves` blocks, which the header
    /// of height `leaves` commits to.
    ///
    /// The store keeps after each height the frontier of the block tree: the path to its newest
    /// leaf. The children of a node on the path are read from the frontier of the newest leaf
    /// under it: its children up to that leaf are complete then, and those after it empty. So a
    /// path takes a frontier per level at most, and fewer the closer `height` is to `leaves`.
    async fn block_path(&self, leaves: u64, height: u64) -> anyhow::Result<BlocksFrontier> {
        let mut frontiers = HashMap::new();
        let (target, _) = self.frontier(&mut frontiers, height).await?;
        let mut proof = vec![target.proof[0].clone()];
        for level in 1..target.proof.len() {
            let below = ARITY.saturating_pow(level as u32 - 1);
            let parent = height / below / ARITY;
            let newest = (parent + 1)
                .saturating_mul(ARITY.saturating_mul(below))
                .saturating_sub(1)
                .min(leaves - 1);
            let (frontier, values) = self.frontier(&mut frontiers, newest).await?;
            ensure!(
                frontier.proof.len() == target.proof.len(),
                "frontiers of different heights"
            );
            let edge = newest / below;
            let values = child_values(&frontier.proof[level], parent, edge, values[level - 1])?;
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
            proof.push(BlockMerkleNode::Branch {
                value: Sha3Node::default(),
                children,
            });
        }
        Ok(BlocksFrontier { pos: height, proof })
    }

    /// The frontier whose newest leaf is `leaf`, the one the store keeps after height `leaf + 1`,
    /// with the value of each node of its path from the leaf up.
    async fn frontier(
        &self,
        read: &mut HashMap<u64, (BlocksFrontier, Vec<Sha3Node>)>,
        leaf: u64,
    ) -> anyhow::Result<(BlocksFrontier, Vec<Sha3Node>)> {
        if let Some(found) = read.get(&leaf) {
            return Ok(found.clone());
        }
        let row = self.0.reader.store().state_row(BlockNumber::new(leaf + 1));
        let row = row.await?.ok_or_else(|| {
            AvailabilityError::NotFound(format!("no state kept after height {}", leaf + 1))
        })?;
        let frontier = row.frontier.context("an empty block tree after a block")?;
        ensure!(
            frontier.pos == leaf,
            "the frontier after {} is of leaf {}",
            leaf + 1,
            frontier.pos
        );
        let mut values = vec![frontier.proof[0].value()];
        for (level, node) in frontier.proof.iter().enumerate().skip(1) {
            let edge = leaf / ARITY.saturating_pow(level as u32 - 1);
            let data = child_values(node, edge / ARITY, edge, values[level - 1])?;
            let digest = <Sha3Digest as DigestAlgorithm<Commitment<Header>, u64, _>>::digest;
            values.push(digest(&data)?);
        }
        read.insert(leaf, (frontier.clone(), values.clone()));
        Ok((frontier, values))
    }

    /// The L1 block that the header of `height` names finalized.
    async fn l1_finalized(&self, height: u64) -> anyhow::Result<u64> {
        let item = self
            .0
            .reader
            .item(height, Wait::Briefly)
            .await
            .map_err(error)?;
        let block = item.proposal.block_header().l1_finalized();
        Ok(block
            .with_context(|| format!("header {height} names no finalized L1 block"))?
            .number())
    }

    /// The stake table events from L1 block `from` through `to`, all of which the store must
    /// hold.
    async fn events(&self, from: u64, to: u64) -> anyhow::Result<Vec<StakeTableEvent>> {
        let store = self.0.reader.store();
        let mut events = Vec::new();
        let mut next = (from, 0);
        loop {
            let page = store.events(next, to, EVENTS_PAGE).await?;
            if page.until.is_none_or(|until| until < to) {
                let message = format!("the store holds no stake table events up to L1 block {to}");
                return Err(AvailabilityError::NotFound(message).into());
            }
            let Some(&((block, index), _)) = page.events.last() else {
                return Ok(events);
            };
            next = (block, index + 1);
            events.extend(page.events.into_iter().map(|(_, event)| event));
        }
    }

    /// The proofs of `namespaces` in the blocks from `start` until `end`, each by namespace, of
    /// those a block has.
    async fn namespace_proofs(
        &self,
        start: u64,
        end: u64,
        namespaces: &[u64],
    ) -> anyhow::Result<Vec<HashMap<u64, NamespaceProof>>> {
        if end <= start {
            let message = format!("requested empty interval [{start}, {end})");
            return Err(AvailabilityError::BadRequest(message).into());
        }
        if end - start > LARGE_RANGE_LIMIT {
            let message = format!(
                "requested range [{start}, {end}) exceeds maximum size {LARGE_RANGE_LIMIT}"
            );
            return Err(AvailabilityError::BadRequest(message).into());
        }
        let proofs = self
            .0
            .read_ranges(
                std::iter::once(start..end),
                LARGE_RANGE_LIMIT,
                |reader, height| {
                    let namespaces = namespaces.to_vec();
                    async move {
                        let (block, common) = futures::try_join!(
                            reader.block(height, Wait::Briefly),
                            reader.vid_common(height, Wait::Briefly)
                        )?;
                        let payload = block.payload();
                        let mut proofs = HashMap::new();
                        for namespace in namespaces {
                            let id = NamespaceId::from(namespace);
                            let Some(index) = payload.ns_table().find_ns_id(&id) else {
                                continue;
                            };
                            let proof = NsProof::new(payload, &index, common.common()).ok_or_else(
                                || Status::internal("failed to construct namespace proof"),
                            )?;
                            let proof = NamespaceProof::new(proof, common.common().clone());
                            proofs.insert(namespace, proof);
                        }
                        Ok(proofs)
                    }
                },
            )
            .await;
        proofs.map_err(error)
    }
}

/// The proof of the payload of `height`.
async fn payload_proof(reader: &Reader, height: u64) -> Result<PayloadProof, Status> {
    let (block, common) = futures::try_join!(
        reader.block(height, Wait::Briefly),
        reader.vid_common(height, Wait::Briefly)
    )?;
    Ok(PayloadProof::new(
        block.payload().clone(),
        common.common().clone(),
    ))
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
