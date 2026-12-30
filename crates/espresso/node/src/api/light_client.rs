use std::{
    cmp::{Ordering, max},
    collections::HashMap,
    fmt::Display,
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use committable::{Commitment, Committable};
use disco_types::status::StatusCode;
use espresso_types::{BlockMerkleTree, Header, NsIndex, NsProof, SeqTypes};
use futures::{TryStreamExt, future::try_join, stream::StreamExt};
use hotshot_query_service::{
    Error, QueryError, QueryResult,
    availability::{
        AvailabilityDataSource, LeafId, LeafQueryData, PayloadQueryData, VidCommonQueryData,
    },
    data_source::{
        VersionedDataSource,
        storage::{NodeStorage, pruning::PrunedHeightDataSource},
    },
    merklized_state::{MerklizedStateDataSource, MerklizedStateHeightPersistence, Snapshot},
    node::BlockId,
    types::HeightIndexed,
};
use hotshot_types::{data::strip::StripSignatures, simple_certificate::QuorumCertificate2};
use itertools::izip;
use jf_merkle_tree_compat::{
    DigestAlgorithm, MerkleTreeScheme,
    internal::MerkleNode,
    prelude::{Sha3Digest, Sha3Node},
};
use light_client::{
    client::NAMESPACES_PARAM_TAG,
    consensus::{
        header::HeaderProof,
        leaf::{CommittedLeaf, LeafProof},
        namespace::NamespaceProof,
    },
};
use tagged_base64::TaggedBase64;
use tokio::spawn;
use versions::NEW_PROTOCOL_VERSION;

/// Construct a proof that the requested leaf is finalized.
///
/// The `finalized` hint is honored when it yields a bounded proof no longer than a direct finality
/// proof, since the client can verify hint-based proofs without signature checks.
pub(crate) async fn get_leaf_proof<State>(
    state: &State,
    requested_leaf: LeafQueryData<SeqTypes>,
    finalized: Option<usize>,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<LeafProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + PrunedHeightDataSource
        + VersionedDataSource
        + Clone
        + Send
        + Sync
        + 'static,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let requested = requested_leaf.height() as usize;
    let new_protocol = requested_leaf.header().version() >= NEW_PROTOCOL_VERSION;

    let mut hint = finalized.filter(|finalized| finalized.saturating_sub(requested) <= chain_limit);

    // New-protocol chains cannot terminate early, so a nearby cert2 may yield a shorter proof.
    if let Some(finalized) = hint
        && new_protocol
        && let Some(cert2_height) = earliest_cert2_height(state, requested as u64).await
        && cert2_height + 1 < finalized as u64
    {
        hint = None;
    }

    if let Some(finalized) = hint {
        get_leaf_proof_with_finalized_assumption(
            state,
            requested_leaf,
            finalized,
            fetch_timeout,
            chain_limit,
        )
        .await
    } else if new_protocol {
        get_leaf_proof_with_cert2(state, requested_leaf, fetch_timeout, chain_limit).await
    } else {
        get_leaf_proof_with_leaf_chain(state, requested_leaf, fetch_timeout, chain_limit).await
    }
}

/// Like [`get_leaf_proof`], for a client that also accepts a [`FinalityProof::Inclusion`].
///
/// Such a proof exists for a leaf whose next header commits to it. For such a leaf, the proof is
/// relative to the `finalized` leaf at any distance: the client accepts no other, since it can
/// check that one without signatures. For any other leaf this is [`get_leaf_proof`].
///
/// [`FinalityProof::Inclusion`]: light_client::consensus::leaf::FinalityProof::Inclusion
pub(crate) async fn get_leaf_proof_with_inclusion<State>(
    state: &State,
    requested_leaf: LeafQueryData<SeqTypes>,
    finalized: Option<usize>,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<LeafProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + MerklizedStateDataSource<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>
        + MerklizedStateHeightPersistence
        + PrunedHeightDataSource
        + VersionedDataSource
        + Clone
        + Send
        + Sync
        + 'static,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let requested = requested_leaf.height() as usize;

    // A client that looks up a leaf by hash cannot tell whether the leaf it trusts is above it.
    let Some(finalized) = finalized.filter(|finalized| *finalized > requested) else {
        let Some(anchor) =
            distant_committed_leaf(state, &requested_leaf, fetch_timeout, chain_limit).await?
        else {
            return get_leaf_proof(state, requested_leaf, None, fetch_timeout, chain_limit).await;
        };
        return inclusion_proof(
            state,
            requested_leaf,
            anchor.leaf.height(),
            Some(anchor),
            fetch_timeout,
        )
        .await;
    };

    // The next leaf names its parent itself. Its header is not under its own block Merkle root.
    if finalized == requested + 1
        || !header_commits_to_parent_leaf(state, requested + 1, fetch_timeout).await?
    {
        return get_leaf_proof(
            state,
            requested_leaf,
            Some(finalized),
            fetch_timeout,
            chain_limit,
        )
        .await;
    }

    let proof = inclusion_proof(
        state,
        requested_leaf.clone(),
        finalized as u64,
        None,
        fetch_timeout,
    )
    .await;
    match proof {
        // The block Merkle state trails the newest leaves, which a chain of leaves still reaches.
        Err(err) if finalized - requested <= chain_limit => {
            tracing::debug!(requested, finalized, %err, "no inclusion proof, using a leaf chain");
            get_leaf_proof_with_finalized_assumption(
                state,
                requested_leaf,
                finalized,
                fetch_timeout,
                chain_limit,
            )
            .await
        },
        proof => proof,
    }
}

/// The leaf the earliest stored cert2 at or after `requested_leaf` commits, if a chain of
/// `chain_limit` leaves does not reach it and the header after `requested_leaf` commits to its parent
/// leaf.
///
/// Clients accept only a leaf of the same epoch, so a cert2 of a later one is no use. The cert2 of the
/// last block of an epoch is always stored, unless this node has yet to fetch it from a peer.
async fn distant_committed_leaf<State>(
    state: &State,
    requested_leaf: &LeafQueryData<SeqTypes>,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<Option<CommittedLeaf>, Error>
where
    State: AvailabilityDataSource<SeqTypes> + VersionedDataSource + Sync,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let requested = requested_leaf.height() as usize;
    let epoch = requested_leaf.qc().data.epoch;
    let cert2 = state
        .read()
        .await
        .map_err(internal)?
        .load_earliest_cert2(requested as u64)
        .await
        .map_err(internal)?;
    // The header after `requested` is under the block Merkle root of a leaf at least 2 above it.
    let nearest = requested as u64 + max(chain_limit as u64 + 1, 2);
    let Some(cert2) =
        cert2.filter(|cert2| cert2.data.block_number >= nearest && Some(cert2.data.epoch) == epoch)
    else {
        return Ok(None);
    };
    if !header_commits_to_parent_leaf(state, requested + 1, fetch_timeout).await? {
        return Ok(None);
    }

    let height = cert2.data.block_number;
    let leaf = state
        .get_leaf(LeafId::Number(height as usize))
        .await
        .with_timeout(fetch_timeout)
        .await
        .ok_or_else(|| not_found(format!("missing leaf {height}, which a cert2 commits")))?;
    if leaf.leaf().commit() != cert2.data.leaf_commit {
        return Err(internal("stored cert2 does not finalize the expected leaf"));
    }
    // The client only hashes this leaf, and the signatures in it can be as large as the cert2.
    let (leaf, _) = leaf.leaf().clone().strip_signatures();
    Ok(Some(CommittedLeaf { leaf, cert2 }))
}

/// Whether the header at `height` has a `parent_leaf_commitment`, as headers from 0.8 on do.
async fn header_commits_to_parent_leaf<State>(
    state: &State,
    height: usize,
    fetch_timeout: Duration,
) -> Result<bool, Error>
where
    State: AvailabilityDataSource<SeqTypes>,
{
    let header = state
        .get_header(BlockId::Number(height))
        .await
        .with_timeout(fetch_timeout)
        .await
        .ok_or_else(|| not_found(format!("unknown header {height}")))?;
    Ok(header.parent_leaf_commitment().is_some())
}

/// Prove `requested_leaf` by the header after it, under the block Merkle root in header `root`.
///
/// `anchor` is the leaf at height `root`, unless the client already trusts that leaf.
async fn inclusion_proof<State>(
    state: &State,
    requested_leaf: LeafQueryData<SeqTypes>,
    root: u64,
    anchor: Option<CommittedLeaf>,
    fetch_timeout: Duration,
) -> Result<LeafProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + MerklizedStateDataSource<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>
        + MerklizedStateHeightPersistence
        + VersionedDataSource
        + Sync,
{
    let child = BlockId::Number(requested_leaf.height() as usize + 1);
    let child = get_header_proof(state, root, child, fetch_timeout).await?;
    let leaf_qc = requested_leaf.qc().clone();

    let mut proof = LeafProof::default();
    proof.push(requested_leaf);
    proof.add_inclusion(child, leaf_qc, anchor);
    Ok(proof)
}

/// The earliest stored cert2 height at or after `height`. Errors are treated as no cert2: this
/// only chooses between proof strategies, and the chosen path will surface any persistent error.
async fn earliest_cert2_height<State>(state: &State, height: u64) -> Option<u64>
where
    State: VersionedDataSource,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let cert2 = state
        .read()
        .await
        .ok()?
        .load_earliest_cert2(height)
        .await
        .ok()??;
    Some(cert2.data.block_number)
}

/// Build a leaf proof for a legacy leaf from the justify QCs of the leaves that follow it.
pub(crate) async fn get_leaf_proof_with_leaf_chain<State>(
    state: &State,
    requested_leaf: LeafQueryData<SeqTypes>,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<LeafProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + PrunedHeightDataSource
        + VersionedDataSource
        + Clone
        + Send
        + Sync
        + 'static,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let requested = requested_leaf.height() as usize;
    let mut tx = state.read().await.map_err(internal)?;
    let latest_height = NodeStorage::block_height(&mut tx).await.map_err(internal)?;
    drop(tx);

    let mut leaves = state.get_leaf_range(requested + 1..latest_height).await;
    let mut proof = LeafProof::default();
    let requested_leaf_qc = requested_leaf.qc().clone();
    proof.push(requested_leaf);

    let mut remaining = chain_limit;
    while let Some(leaf) = leaves.next().await {
        let leaf = leaf
            .with_timeout(fetch_timeout)
            .await
            .ok_or_else(|| not_found("missing leaves"))?;

        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| chain_too_long(requested, chain_limit))?;

        // HotStuff commit rules cannot terminate a chain of new-protocol leaves; switch to cert2.
        if leaf.header().version() >= NEW_PROTOCOL_VERSION {
            complete_proof_with_cert2(
                state,
                &mut proof,
                leaf,
                requested_leaf_qc.clone(),
                fetch_timeout,
                remaining,
            )
            .await?;
            return Ok(proof);
        }

        if proof.push(leaf) {
            return Ok(proof);
        }
    }

    // There is no stored legacy QC chain to fall back on: it could only close a chain whose tip was
    // legacy, and every network is past the 0.6 cutover, so running out of leaves is a 404.
    Err(not_found("not enough leaves to prove finality"))
}

/// Build a leaf proof for the new protocol using certificate2 finality.
///
/// Certificate2 directly commits the leaf at `cert2.data.block_number`. The indirect commit rule then
/// commits all of that leaf's uncommitted ancestors. If cert2 directly commits the requested leaf,
/// the proof contains only that leaf plus cert2. Otherwise, the proof includes the chain from the
/// requested leaf through the directly committed descendant; the verifier checks parent commitments
/// to prove the requested leaf is on that finalized chain.
pub(crate) async fn get_leaf_proof_with_cert2<State>(
    state: &State,
    requested_leaf: LeafQueryData<SeqTypes>,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<LeafProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + PrunedHeightDataSource
        + VersionedDataSource
        + Clone
        + Send
        + Sync
        + 'static,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let mut proof = LeafProof::default();
    let requested_leaf_qc = requested_leaf.qc().clone();
    complete_proof_with_cert2(
        state,
        &mut proof,
        requested_leaf,
        requested_leaf_qc,
        fetch_timeout,
        chain_limit,
    )
    .await?;
    Ok(proof)
}

/// Extend `proof` from `leaf` to the leaf directly committed by the earliest stored cert2, adding
/// at most `chain_limit` leaves.
async fn complete_proof_with_cert2<State>(
    state: &State,
    proof: &mut LeafProof,
    leaf: LeafQueryData<SeqTypes>,
    requested_leaf_qc: QuorumCertificate2<SeqTypes>,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<(), Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + PrunedHeightDataSource
        + VersionedDataSource
        + Clone
        + Send
        + Sync
        + 'static,
    for<'a> State::ReadOnly<'a>: NodeStorage<SeqTypes>,
{
    let start_height = leaf.height();
    let start_commit = leaf.leaf().commit();
    let limit = chain_limit as u64;

    // The new leaf may already complete a HotStuff chain begun before the protocol cutover.
    if proof.push(leaf) {
        return Ok(());
    }

    let stored = state
        .read()
        .await
        .map_err(internal)?
        .load_earliest_cert2(start_height)
        .await
        .map_err(internal)?;

    let earliest = stored.as_ref().map(|cert2| cert2.data.block_number);
    let Some(cert2) = stored.filter(|cert2| cert2.data.block_number <= start_height + limit) else {
        // An indirectly finalized leaf has no cert2 of its own, so its descendants are asked, one
        // at a time. A cert2 no peer has never resolves, hence the timeout per step. This node has
        // no use for a cert2 it stripped, so those are not asked for.
        let heights = async {
            let stripped = state.load_stripped_height().await?;
            let mut tx = state.read().await?;
            let known_height = NodeStorage::block_height(&mut tx).await? as u64;
            let heights = start_height..(start_height + limit + 1).min(known_height);
            anyhow::Ok(heights.filter(move |height| {
                !stripped.is_some_and(|stripped| stripped.is_cert2_stripped(*height))
            }))
        }
        .await
        // A miss either way, and a failing store should not be asked once more per height.
        .inspect_err(|err| {
            tracing::warn!(
                %err,
                height = start_height,
                "failed to load the stored heights, skipping cert2 fetch"
            )
        })
        .ok();
        if let Some(heights) = heights {
            let state = state.clone();
            spawn(async move {
                for height in heights {
                    if state
                        .get_cert2(height)
                        .await
                        .with_timeout(fetch_timeout)
                        .await
                        .is_some()
                    {
                        break;
                    }
                }
            });
        }
        return Err(not_found(match earliest {
            None => format!("no cert2 finality proof available at or after height {start_height}"),
            Some(height) => format!(
                "earliest cert2 finality proof (height {height}) is more than {chain_limit} \
                 leaves past height {start_height}"
            ),
        }));
    };

    let cert2_height = cert2.data.block_number;
    if cert2_height < start_height {
        return Err(not_found(
            "cert2 finality proof is older than requested leaf",
        ));
    }

    if cert2_height == start_height {
        if start_commit != cert2.data.leaf_commit {
            return Err(internal("stored cert2 does not finalize the expected leaf"));
        }
        proof.add_certificate(Arc::new(cert2), requested_leaf_qc);
        return Ok(());
    }

    let mut leaves = state
        .get_leaf_range(start_height as usize + 1..cert2_height as usize + 1)
        .await;
    // Extend the proof chain until we reach the leaf directly committed by cert2. Once that leaf is
    // present and matches cert2's commitment, the requested leaf is finalized by the indirect
    // commit rule.
    while let Some(leaf) = leaves.next().await {
        let leaf = leaf
            .with_timeout(fetch_timeout)
            .await
            .ok_or_else(|| not_found("missing leaves"))?;

        if leaf.height() == cert2_height {
            if leaf.leaf().commit() != cert2.data.leaf_commit {
                return Err(internal("stored cert2 does not finalize the expected leaf"));
            }
            if !proof.push(leaf) {
                proof.add_certificate(Arc::new(cert2), requested_leaf_qc);
            }
            return Ok(());
        }
        if proof.push(leaf) {
            return Ok(());
        }
    }

    Err(not_found("missing cert2 leaf"))
}

pub(crate) async fn get_leaf_proof_with_finalized_assumption<State>(
    state: &State,
    requested_leaf: LeafQueryData<SeqTypes>,
    finalized: usize,
    fetch_timeout: Duration,
    chain_limit: usize,
) -> Result<LeafProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>,
{
    let requested = requested_leaf.height() as usize;
    // If we have a known-finalized block, we will not need a final 2-chain of QCs to prove
    // the last leaf in the result finalized, since we will either terminate with a 3-chain
    // of leaves or at the `finalized` leaf.
    if finalized <= requested {
        return Err(Error::Custom {
            message: format!(
                "finalized leaf height ({finalized}) must be greater than requested ({requested})"
            ),
            status: StatusCode::BAD_REQUEST,
        });
    }
    if finalized - requested > chain_limit {
        return Err(Error::Custom {
            message: format!(
                "finalized leaf height ({finalized}) is more than {chain_limit} blocks past the \
                 requested leaf ({requested}); request a proof without the finalized parameter \
                 instead"
            ),
            status: StatusCode::BAD_REQUEST,
        });
    }

    let mut leaves = state.get_leaf_range(requested + 1..finalized).await;
    let mut proof = LeafProof::default();
    proof.push(requested_leaf);

    while let Some(leaf) = leaves.next().await {
        let leaf = leaf
            .with_timeout(fetch_timeout)
            .await
            .ok_or_else(|| not_found("missing leaves"))?;

        if proof.push(leaf) {
            return Ok(proof);
        }
    }

    Ok(proof)
}

/// The reads behind a header proof.
///
/// Implemented over a fetching data source (the HTTP endpoint, which may fetch a missing header
/// from peers) and over `SqlStorage` (the request responder, local reads only).
#[async_trait]
pub(crate) trait HeaderProofReads: Send + Sync {
    /// The header with `id`.
    async fn header(&self, id: BlockId<SeqTypes>) -> Result<Header, Error>;

    /// The path to `height` in the block Merkle tree at the snapshot of `index`.
    async fn block_path(&self, index: u64, height: u64) -> QueryResult<BlockMerkleProof>;

    /// The height of the newest block Merkle tree snapshot.
    async fn last_state_height(&self) -> QueryResult<usize>;
}

/// `HeaderProofReads` over a data source; a missing header is fetched for up to `fetch_timeout`.
struct DataSourceReads<'a, State> {
    state: &'a State,
    fetch_timeout: Duration,
}

#[async_trait]
impl<State> HeaderProofReads for DataSourceReads<'_, State>
where
    State: AvailabilityDataSource<SeqTypes>
        + MerklizedStateDataSource<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>
        + MerklizedStateHeightPersistence
        + VersionedDataSource
        + Sync,
{
    async fn header(&self, id: BlockId<SeqTypes>) -> Result<Header, Error> {
        self.state
            .get_header(id)
            .await
            .with_timeout(self.fetch_timeout)
            .await
            .ok_or_else(|| not_found(format!("unknown header {id}")))
    }

    async fn block_path(&self, index: u64, height: u64) -> QueryResult<BlockMerkleProof> {
        MerklizedStateDataSource::<SeqTypes, BlockMerkleTree, _>::get_path(
            self.state,
            Snapshot::Index(index),
            height,
        )
        .await
    }

    async fn last_state_height(&self) -> QueryResult<usize> {
        self.state.get_last_state_height().await
    }
}

pub(crate) async fn get_header_proof<State>(
    state: &State,
    root: u64,
    requested: BlockId<SeqTypes>,
    fetch_timeout: Duration,
) -> Result<HeaderProof, Error>
where
    State: AvailabilityDataSource<SeqTypes>
        + MerklizedStateDataSource<SeqTypes, BlockMerkleTree, { BlockMerkleTree::ARITY }>
        + MerklizedStateHeightPersistence
        + VersionedDataSource
        + Sync,
{
    header_proof(
        &DataSourceReads {
            state,
            fetch_timeout,
        },
        root,
        requested,
    )
    .await
}

/// The header `requested` with its block Merkle path at snapshot `root`.
///
/// Falls back to a path rebuilt from the newest snapshot when the state at `root` is pruned.
pub(crate) async fn header_proof(
    reads: &impl HeaderProofReads,
    root: u64,
    requested: BlockId<SeqTypes>,
) -> Result<HeaderProof, Error> {
    let header = reads.header(requested).await?;
    if header.height() >= root {
        return Err(Error::Custom {
            message: format!(
                "height ({}) must be less than root ({root})",
                header.height()
            ),
            status: StatusCode::BAD_REQUEST,
        });
    }
    let path = match reads.block_path(root, header.height()).await {
        Ok(path) => path,
        Err(err) if matches!(err.status(), StatusCode::NOT_FOUND | StatusCode::GONE) => {
            // No usable snapshot at `root` (pruned or missing): rebuild from the newest one.
            let head = reads.last_state_height().await.map_err(merkle_error)? as u64;
            if head <= root {
                return Err(merkle_error(err));
            }
            return rebuild_header_path(reads, root, header, head).await;
        },
        Err(err) => return Err(merkle_error(err)),
    };

    Ok(HeaderProof::new(header, path))
}

fn merkle_error(source: QueryError) -> Error {
    Error::MerklizedState {
        source: source.into(),
    }
}

/// Prove `header` against `root` using the snapshot at `head`, when the state at `root` is pruned.
///
/// The result is verified against the commitment in header `root`.
async fn rebuild_header_path(
    reads: &impl HeaderProofReads,
    root: u64,
    header: Header,
    head: u64,
) -> Result<HeaderProof, Error> {
    let frontier = reads
        .block_path(head, root - 1)
        .await
        .map_err(merkle_error)?;
    let target = reads
        .block_path(head, header.height())
        .await
        .map_err(merkle_error)?;
    let root_header = reads.header(BlockId::Number(root as usize)).await?;

    let proof = rebuild_block_proof(root, &frontier, &target).map_err(internal)?;
    let proof = HeaderProof::new(header, proof);
    proof
        .verify_ref(root_header.block_merkle_tree_root())
        .map_err(|err| {
            internal(format!(
                "rebuilt block merkle path does not match root {root}: {err:#}"
            ))
        })?;
    Ok(proof)
}

pub(crate) type BlockMerkleProof = <BlockMerkleTree as MerkleTreeScheme>::MembershipProof;
type BlockMerkleNode = MerkleNode<Commitment<Header>, u64, Sha3Node>;

/// The path to `target.pos` in the block tree of the first `num_leaves` leaves.
///
/// Both proofs come from one snapshot with more than `num_leaves` leaves; `frontier` is for leaf
/// `num_leaves - 1`. Subtrees left of the frontier are full and unchanged since, subtrees right of
/// it are empty, and the frontier nodes are recomputed.
pub(crate) fn rebuild_block_proof(
    num_leaves: u64,
    frontier: &BlockMerkleProof,
    target: &BlockMerkleProof,
) -> Result<BlockMerkleProof> {
    ensure!(
        frontier.pos + 1 == num_leaves,
        "frontier proof is for leaf {}, expected {}",
        frontier.pos,
        num_leaves.wrapping_sub(1),
    );
    ensure!(target.pos < num_leaves, "target leaf is beyond the tree");
    ensure!(
        frontier.proof.len() == target.proof.len(),
        "proofs have different heights"
    );

    // Value of the frontier node at each level, starting with the leaf.
    let mut edge_values = vec![frontier.proof[0].value()];
    for (level, node) in frontier.proof.iter().enumerate().skip(1) {
        let edge = frontier.pos / ARITY.pow(level as u32 - 1);
        let data = child_values(node, edge / ARITY, edge, edge_values[level - 1])?;
        edge_values.push(<Sha3Digest as DigestAlgorithm<
            Commitment<Header>,
            u64,
            _,
        >>::digest(&data)?);
    }

    let mut proof = vec![target.proof[0].clone()];
    for (level, node) in target.proof.iter().enumerate().skip(1) {
        let divisor = ARITY.pow(level as u32 - 1);
        let edge = frontier.pos / divisor;
        let data = child_values(
            node,
            target.pos / divisor / ARITY,
            edge,
            edge_values[level - 1],
        )?;
        let children = data
            .iter()
            .enumerate()
            .map(|(n, value)| {
                let index = target.pos / divisor / ARITY * ARITY + n as u64;
                Arc::new(match index.cmp(&edge) {
                    Ordering::Greater => BlockMerkleNode::Empty,
                    _ => BlockMerkleNode::ForgettenSubtree { value: *value },
                })
            })
            .collect();
        proof.push(BlockMerkleNode::Branch {
            value: Sha3Node::default(),
            children,
        });
    }
    Ok(BlockMerkleProof {
        pos: target.pos,
        proof,
    })
}

const ARITY: u64 = BlockMerkleTree::ARITY as u64;

/// Child values of `node`, whose children have indices `parent * ARITY + n` at their level, in the
/// tree where the rightmost non-empty node of that level is `edge` with value `edge_value`.
fn child_values(
    node: &BlockMerkleNode,
    parent: u64,
    edge: u64,
    edge_value: Sha3Node,
) -> Result<Vec<Sha3Node>> {
    let BlockMerkleNode::Branch { children, .. } = node else {
        bail!("expected a branch node in the proof");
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

pub(crate) async fn fetch_block_data_range<State>(
    state: &State,
    start: usize,
    end: usize,
    fetch_timeout: Duration,
    large_object_range_limit: usize,
) -> Result<
    Vec<(
        Header,
        PayloadQueryData<SeqTypes>,
        VidCommonQueryData<SeqTypes>,
    )>,
    Error,
>
where
    State: AvailabilityDataSource<SeqTypes>,
{
    if end <= start {
        return Err(Error::Custom {
            message: format!("requested empty interval [{start}, {end})"),
            status: StatusCode::BAD_REQUEST,
        });
    }
    if end - start > large_object_range_limit {
        return Err(Error::Custom {
            message: format!(
                "requested range [{start}, {end}) exceeds maximum size {large_object_range_limit}"
            ),
            status: StatusCode::BAD_REQUEST,
        });
    }

    let fetch_headers = async move {
        state
            .get_header_range(start..end)
            .await
            .enumerate()
            .then(|(i, fetch)| async move {
                fetch
                    .with_timeout(fetch_timeout)
                    .await
                    .ok_or_else(|| Error::Custom {
                        message: format!("missing header {}", start + i),
                        status: StatusCode::NOT_FOUND,
                    })
            })
            .try_collect::<Vec<_>>()
            .await
    };
    let fetch_payloads = async move {
        state
            .get_payload_range(start..end)
            .await
            .enumerate()
            .then(|(i, fetch)| async move {
                fetch
                    .with_timeout(fetch_timeout)
                    .await
                    .ok_or_else(|| Error::Custom {
                        message: format!("missing payload {}", start + i),
                        status: StatusCode::NOT_FOUND,
                    })
            })
            .try_collect::<Vec<_>>()
            .await
    };
    let fetch_vid_commons = async move {
        state
            .get_vid_common_range(start..end)
            .await
            .enumerate()
            .then(|(i, fetch)| async move {
                fetch
                    .with_timeout(fetch_timeout)
                    .await
                    .ok_or_else(|| Error::Custom {
                        message: format!("missing VID common {}", start + i),
                        status: StatusCode::NOT_FOUND,
                    })
            })
            .try_collect::<Vec<_>>()
            .await
    };
    let (headers, (payloads, vid_commons)) =
        try_join(fetch_headers, try_join(fetch_payloads, fetch_vid_commons)).await?;

    Ok(izip!(headers, payloads, vid_commons).collect())
}

/// Single-namespace version of [`get_namespaces_proof_range`].
pub(crate) async fn get_namespace_proof_range<State>(
    state: &State,
    start: usize,
    end: usize,
    namespace: u64,
    fetch_timeout: Duration,
    large_object_range_limit: usize,
) -> Result<Vec<NamespaceProof>, Error>
where
    State: AvailabilityDataSource<SeqTypes>,
{
    let blocks = get_namespaces_proof_range(
        state,
        start,
        end,
        &[namespace],
        fetch_timeout,
        large_object_range_limit,
    )
    .await?;
    Ok(blocks
        .into_iter()
        .map(|mut block| {
            block
                .remove(&namespace)
                .unwrap_or_else(NamespaceProof::not_present)
        })
        .collect())
}

pub(crate) async fn get_namespaces_proof_range<State>(
    state: &State,
    start: usize,
    end: usize,
    namespaces: &[u64],
    fetch_timeout: Duration,
    large_object_range_limit: usize,
) -> Result<Vec<HashMap<u64, NamespaceProof>>, Error>
where
    State: AvailabilityDataSource<SeqTypes>,
{
    fetch_block_data_range(state, start, end, fetch_timeout, large_object_range_limit)
        .await?
        .into_iter()
        .map(|(header, payload, vid_common)| {
            namespaces
                .iter()
                .filter_map(|&namespace| {
                    let ns_index = header.ns_table().find_ns_id(&namespace.into())?;
                    Some(
                        build_namespace_proof(&payload, &ns_index, &vid_common)
                            .map(|proof| (namespace, proof)),
                    )
                })
                .collect::<Result<HashMap<_, _>, _>>()
        })
        .collect()
}

/// Decode the `namespaces` path segment: a `TaggedBase64` string tagged `NS` wrapping a
/// JSON-encoded `Vec<u64>`.
pub(crate) fn parse_namespaces_str(encoded: &str) -> anyhow::Result<Vec<u64>> {
    let encoded: TaggedBase64 = encoded
        .parse()
        .map_err(|err| anyhow::anyhow!("invalid namespaces parameter: {err}"))?;
    if encoded.tag() != NAMESPACES_PARAM_TAG {
        anyhow::bail!(
            "invalid namespaces parameter tag: expected {NAMESPACES_PARAM_TAG}, got {}",
            encoded.tag()
        );
    }
    serde_json::from_slice(&encoded.value())
        .map_err(|err| anyhow::anyhow!("invalid namespaces parameter: {err}"))
}

/// Construct a [`NamespaceProof`] for the namespace at `ns_index` of the given block.
fn build_namespace_proof(
    payload: &PayloadQueryData<SeqTypes>,
    ns_index: &NsIndex,
    vid_common: &VidCommonQueryData<SeqTypes>,
) -> Result<NamespaceProof, Error> {
    let ns_proof =
        NsProof::new(payload.data(), ns_index, vid_common.common()).ok_or_else(|| {
            Error::Custom {
                message: "failed to construct namespace proof".into(),
                status: StatusCode::INTERNAL_SERVER_ERROR,
            }
        })?;
    Ok(NamespaceProof::new(ns_proof, vid_common.common().clone()))
}

fn internal(err: impl Display) -> Error {
    Error::Custom {
        message: err.to_string(),
        status: StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn not_found(msg: impl Into<String>) -> Error {
    Error::Custom {
        message: msg.into(),
        status: StatusCode::NOT_FOUND,
    }
}

fn chain_too_long(requested: usize, chain_limit: usize) -> Error {
    not_found(format!(
        "no finality proof found within {chain_limit} leaves of requested leaf {requested}"
    ))
}

#[cfg(test)]
pub(super) mod test {
    use std::{fmt::Debug, future, marker::PhantomData, sync::Mutex};

    use axum::{Router, extract::Path, http::HeaderMap, routing::get};
    use committable::Committable;
    use disco_types::error::Error;
    use espresso_api::{error::AvailabilityError, v1};
    use espresso_types::BLOCK_MERKLE_TREE_HEIGHT;
    use futures::future::join_all;
    use hotshot_query_service::{
        availability::{BlockQueryData, TransactionIndex, VidCommonQueryData},
        data_source::{
            Transaction,
            storage::{
                AvailabilityStorage, UpdateAvailabilityStorage,
                pruning::{PrunerCfg, StrippedHeight},
                sql::StorageConnectionType,
            },
        },
        fetching::provider::TrustedQueryServiceProvider,
        merklized_state::{MerklizedState, UpdateStateData},
    };
    use hotshot_types::{
        data::{ViewNumber, digest_form::HasDigestForm},
        simple_vote::Vote2Data,
    };
    use http_wire::{ServerError, respond};
    use itertools::Itertools;
    use jf_merkle_tree_compat::{
        AppendableMerkleTreeScheme, ToTraversalPath, prelude::SHA3MerkleTree,
    };
    use light_client::{
        client::{Client as _, FallbackClient, QueryServiceClient},
        consensus::leaf::{FinalityProof, LeafProofHint},
        testing::{
            AlwaysTrueQuorum, LEAF_CHAIN_EPOCH_HEIGHT, TestClient, VersionCheckQuorum,
            custom_leaf_chain_with_upgrade, custom_leaf_chain_with_upgrades, leaf_chain,
            leaf_chain_with_upgrade, slh_dsa_signatures,
        },
    };
    use rstest_reuse::apply;
    use tokio::{
        net::TcpListener,
        time::{sleep, timeout},
    };
    use vbs::version::Version;
    use versions::{
        DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_REWARD_VERSION, EPOCH_VERSION, FEE_VERSION,
        NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, TIMEOUT_EPOCH_VERSION, Upgrade,
    };

    use super::*;
    use crate::{
        api::{
            ApiState, StorageState,
            data_source::{Provider, testing::TestableSqlDataSource},
            state::NodeApiStateImpl,
            test::sql_data_sources,
        },
        request_response::data_source::RequestStorage,
    };

    const CHAIN_LIMIT: usize = 500;

    fn cert2_for_leaf(leaf: &LeafQueryData<SeqTypes>) -> espresso_types::Certificate2<SeqTypes> {
        let data = Vote2Data {
            leaf_commit: leaf.leaf().commit(),
            epoch: leaf.qc().data.epoch.unwrap(),
            block_number: leaf.height(),
        };
        espresso_types::Certificate2::new(
            data.clone(),
            data.commit(),
            leaf.leaf().view_number(),
            None,
            PhantomData,
        )
    }

    #[apply(sql_data_sources)]
    async fn test_two_chain<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Insert some leaves, forming a chain.
        let leaves = leaf_chain(1..=3, EPOCH_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.insert_leaf(&leaves[1]).await.unwrap();
            tx.insert_leaf(&leaves[2]).await.unwrap();
            tx.commit().await.unwrap();
        }

        // Ask for the first leaf; it is proved finalized by the chain formed along with the second.
        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_finalized<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Insert a single leaf. We will not be able to provide proofs ending in a leaf chain, but
        // we can return a leaf if the leaf after it is already known to be finalized.
        let leaves = leaf_chain(1..=2, EPOCH_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let proof = get_leaf_proof_with_finalized_assumption(
            &ds,
            leaves[0].clone(),
            2,
            Duration::MAX,
            CHAIN_LIMIT,
        )
        .await
        .unwrap();
        assert_eq!(
            proof
                .verify(LeafProofHint::assumption(leaves[1].leaf()))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_new_protocol_finalized_assumption<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        let leaves = leaf_chain(1..=2, NEW_PROTOCOL_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let proof = get_leaf_proof_with_finalized_assumption(
            &ds,
            leaves[0].clone(),
            2,
            Duration::MAX,
            CHAIN_LIMIT,
        )
        .await
        .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::Assumption));
        assert_eq!(
            proof
                .verify(LeafProofHint::assumption(leaves[1].leaf()))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_new_protocol_cert2<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        let leaves = leaf_chain(1..=2, NEW_PROTOCOL_VERSION).await;
        let cert2_leaf = &leaves[1];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.insert_leaf(cert2_leaf).await.unwrap();
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        let proof = get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::MAX, CHAIN_LIMIT)
            .await
            .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_new_protocol_cert2_chain_limit<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // A proof for the first leaf must extend to the nearest cert2, three leaves away.
        let leaves = leaf_chain(1..=4, NEW_PROTOCOL_VERSION).await;
        let cert2_leaf = &leaves[3];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::MAX, 2)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        let proof = get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::MAX, 3)
            .await
            .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_new_protocol_hint_vs_cert2<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        let leaves = leaf_chain(1..=5, NEW_PROTOCOL_VERSION).await;
        let cert2_leaf = &leaves[1];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        // The cert2 at height 2 beats the hint at height 5, so the hint is ignored.
        let proof = get_leaf_proof(&ds, leaves[0].clone(), Some(5), Duration::MAX, CHAIN_LIMIT)
            .await
            .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );

        // A hint at height 3 ties the cert2 proof length, so the hint wins.
        let proof = get_leaf_proof(&ds, leaves[0].clone(), Some(3), Duration::MAX, CHAIN_LIMIT)
            .await
            .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::Assumption));
        assert_eq!(
            proof
                .verify(LeafProofHint::assumption(leaves[2].leaf()))
                .await
                .unwrap(),
            leaves[0]
        );

        // With no cert2 at or after the requested height, the hint is honored.
        let proof = get_leaf_proof(&ds, leaves[2].clone(), Some(5), Duration::MAX, CHAIN_LIMIT)
            .await
            .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::Assumption));
        assert_eq!(
            proof
                .verify(LeafProofHint::assumption(leaves[4].leaf()))
                .await
                .unwrap(),
            leaves[2]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_distant_hint_falls_through<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Legacy leaves 1-3 upgrade to the new protocol at height 4, with a cert2 at height 5, so
        // both fall-through paths have a bounded proof available.
        let leaves = leaf_chain_with_upgrade(
            1..=5,
            4,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
        )
        .await;
        let cert2_leaf = &leaves[4];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        // A hint more than `chain_limit` past a legacy leaf is ignored in favor of a QC chain.
        let proof = get_leaf_proof(
            &ds,
            leaves[0].clone(),
            Some(1000),
            Duration::MAX,
            CHAIN_LIMIT,
        )
        .await
        .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::HotStuff2 { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );

        // A hint more than `chain_limit` past a new-protocol leaf is ignored in favor of cert2.
        let proof = get_leaf_proof(
            &ds,
            leaves[3].clone(),
            Some(1000),
            Duration::MAX,
            CHAIN_LIMIT,
        )
        .await
        .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[3]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_qc_chain_chain_limit<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Proving the first leaf finalized requires walking the two subsequent leaves.
        let leaves = leaf_chain(1..=3, EPOCH_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, 1)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        let proof = get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, 2)
            .await
            .unwrap();
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_finalized_hint_too_far<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        let leaves = leaf_chain(1..=2, EPOCH_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_finalized_assumption(
            &ds,
            leaves[0].clone(),
            1000,
            Duration::MAX,
            10,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }

    #[apply(sql_data_sources)]
    async fn test_qc_chain_new_protocol_cutover<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Upgrade mid-chain and skew view numbers so no HotStuff 2-chain ever forms; the proof
        // for the first (pre-upgrade) leaf must fall through to cert2 finality.
        let leaves = custom_leaf_chain_with_upgrade(
            1..=4,
            2,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
            |proposal| {
                proposal.view_number = ViewNumber::new(proposal.block_header.height() * 2);
            },
        )
        .await;
        assert_eq!(leaves[0].header().version(), DRB_AND_HEADER_UPGRADE_VERSION);
        assert_eq!(leaves[1].header().version(), NEW_PROTOCOL_VERSION);
        let cert2_leaf = &leaves[3];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_qc_chain_new_protocol_cutover_two_chain<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Upgrade at height 3: the HotStuff2 chain begun before the cutover completes without
        // needing a cert2 (none is stored).
        let leaves = leaf_chain_with_upgrade(
            1..=3,
            3,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
        )
        .await;
        assert_eq!(leaves[1].header().version(), DRB_AND_HEADER_UPGRADE_VERSION);
        assert_eq!(leaves[2].header().version(), NEW_PROTOCOL_VERSION);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::HotStuff2 { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&VersionCheckQuorum::new(
                    leaves.iter().map(|leaf| leaf.leaf().clone()),
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_qc_chain_last_legacy_leaf_uses_cert2<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Upgrade at height 2: any 2-chain proving the last legacy leaf spans the cutover, so the
        // prover must fall through to the cert2 at height 3 instead.
        let leaves = leaf_chain_with_upgrade(
            1..=4,
            2,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
        )
        .await;
        assert_eq!(leaves[0].header().version(), DRB_AND_HEADER_UPGRADE_VERSION);
        assert_eq!(leaves[1].header().version(), NEW_PROTOCOL_VERSION);

        let cert2_leaf = &leaves[2];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&VersionCheckQuorum::new(
                    leaves.iter().map(|leaf| leaf.leaf().clone()),
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    /// With a gapless cutover, the leaf two before the cutover (`upgrade_height
    /// - 2`) is finalized by the old protocol: its HotStuff2 2-chain completes
    /// within pre-cutover leaves (deciding QC belongs to `upgrade_height - 1`,
    /// still V5), so no cert2 is needed.
    #[apply(sql_data_sources)]
    async fn test_leaf_before_cutover_uses_hotstuff2<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Cutover at height 4, so `upgrade_height - 2` is height 2 (leaves[1]).
        let leaves = leaf_chain_with_upgrade(
            1..=5,
            4,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
        )
        .await;
        assert!(leaves[1].header().version() < NEW_PROTOCOL_VERSION);
        assert!(leaves[3].header().version() >= NEW_PROTOCOL_VERSION);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[1].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::HotStuff2 { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&VersionCheckQuorum::new(
                    leaves.iter().map(|leaf| leaf.leaf().clone()),
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[1]
        );
    }

    /// When a view gap at the cutover prevents a HotStuff2 2-chain from
    /// completing within pre-cutover leaves, the leaf two before the cutover
    /// (`upgrade_height - 2`) instead falls through to cert2 finality. Skewing
    /// the view numbers breaks the consecutive-view requirement, so no 2-chain
    /// forms and the proof terminates at the first cert2.
    #[apply(sql_data_sources)]
    async fn test_leaf_before_cutover_uses_cert2<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Cutover at height 4, so `upgrade_height - 2` is height 2 (leaves[1]).
        // Skewed views mean no HotStuff2 2-chain ever forms.
        let leaves = custom_leaf_chain_with_upgrade(
            1..=5,
            4,
            Upgrade::new(DRB_AND_HEADER_UPGRADE_VERSION, NEW_PROTOCOL_VERSION),
            |proposal| {
                proposal.view_number = ViewNumber::new(proposal.block_header.height() * 2);
            },
        )
        .await;
        assert!(leaves[1].header().version() < NEW_PROTOCOL_VERSION);
        assert!(leaves[3].header().version() >= NEW_PROTOCOL_VERSION);
        let cert2_leaf = &leaves[3];
        let cert2 = cert2_for_leaf(cert2_leaf);

        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.insert_cert2(cert2_leaf.height(), cert2).await.unwrap();
            tx.commit().await.unwrap();
        }

        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[1].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[1]
        );
    }

    /// Every leaf of a history whose tip is past the 0.6 cutover is proved from stored leaves and
    /// cert2s alone, with no legacy QC chain stored.
    #[apply(sql_data_sources)]
    async fn test_leaf_proofs_across_history<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        // Every protocol version from mainnet's 0.2 genesis on, with the height it took effect.
        const UPGRADES: [(u64, Version); 4] = [
            (6, EPOCH_VERSION),
            (11, DRB_AND_HEADER_UPGRADE_VERSION),
            (16, EPOCH_REWARD_VERSION),
            (21, NEW_PROTOCOL_VERSION),
        ];
        // A view fails just before each of these heights, under HotStuff and under HotStuff2.
        const FAILED_VIEWS_BEFORE: [u64; 2] = [3, 13];
        const CERT2_HEIGHTS: [u64; 3] = [22, 24, 25];

        let view_of = |height: u64| {
            height + FAILED_VIEWS_BEFORE.iter().filter(|&&h| h <= height).count() as u64
        };
        let leaves = custom_leaf_chain_with_upgrades(1..=25, FEE_VERSION, &UPGRADES, |proposal| {
            proposal.view_number = ViewNumber::new(view_of(proposal.block_header.height()));
            // Upgrades take effect by view, so failed views move where each one starts.
            if let Some(cert) = &mut proposal.upgrade_certificate {
                let (height, _) = UPGRADES
                    .into_iter()
                    .find(|(_, version)| *version == cert.data.new_version)
                    .unwrap();
                let first_view = ViewNumber::new(view_of(height));
                cert.data.old_version_last_view = first_view - 1;
                cert.data.new_version_first_view = first_view;
                cert.data.decide_by = first_view;
            }
        })
        .await;
        let leaf_at = |height: u64| &leaves[height as usize - 1];

        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();
        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            for height in CERT2_HEIGHTS {
                tx.insert_cert2(height, cert2_for_leaf(leaf_at(height)))
                    .await
                    .unwrap();
            }
            tx.commit().await.unwrap();
        }

        let quorum = VersionCheckQuorum::new(
            leaves.iter().map(|leaf| leaf.leaf().clone()),
            LEAF_CHAIN_EPOCH_HEIGHT,
        );
        for leaf in &leaves {
            let height = leaf.height();
            let proof = get_leaf_proof(&ds, leaf.clone(), None, Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap_or_else(|err| panic!("no proof for height {height}: {err:#}"));
            match height {
                // A 3-chain, which past a failed view closes later on.
                1..=4 => assert!(matches!(proof.proof(), FinalityProof::HotStuff { .. })),
                // From 5, the first 2-chain closes before the 3-chain does.
                5..=19 => assert!(matches!(proof.proof(), FinalityProof::HotStuff2 { .. })),
                // The last legacy leaf's 2-chain would span the cutover.
                _ => assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. })),
            }
            assert_eq!(
                proof.verify(LeafProofHint::Quorum(&quorum)).await.unwrap(),
                *leaf,
                "height {height}"
            );
        }

        // The client may instead name a leaf it already trusts, here the next one.
        for (leaf, finalized) in leaves.iter().tuple_windows() {
            let height = leaf.height();
            let proof = get_leaf_proof(
                &ds,
                leaf.clone(),
                Some(finalized.height() as usize),
                Duration::MAX,
                CHAIN_LIMIT,
            )
            .await
            .unwrap_or_else(|err| panic!("no proof for height {height}: {err:#}"));
            assert!(
                matches!(proof.proof(), FinalityProof::Assumption),
                "height {height}"
            );
            assert_eq!(
                proof
                    .verify(LeafProofHint::<AlwaysTrueQuorum>::Assumption(
                        finalized.leaf()
                    ))
                    .await
                    .unwrap(),
                *leaf,
                "height {height}"
            );
        }
    }

    #[apply(sql_data_sources)]
    async fn test_bad_finalized<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Insert a single leaf. If we request this leaf but provide a finalized leaf which is
        // earlier, we should fail.
        let leaves = leaf_chain(1..2, EPOCH_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_finalized_assumption(
            &ds,
            leaves[0].clone(),
            0,
            Duration::MAX,
            CHAIN_LIMIT,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }

    #[apply(sql_data_sources)]
    async fn test_no_chain<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Insert multiple leaves that don't chain. We will not be able to prove these are
        // finalized.
        let leaves = leaf_chain(1..=4, EPOCH_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.insert_leaf(&leaves[2]).await.unwrap();
            tx.insert_leaf(&leaves[3]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_leaf_chain(
            &ds,
            leaves[0].clone(),
            Duration::from_secs(1),
            CHAIN_LIMIT,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        // Even if we start from a finalized leave that extends one of the leaves we do have (4,
        // extends 3) we fail to generate a proof because we can't generate a chain from the
        // requested leaf (1) to the finalized leaf (4), since leaf 2 is missing.
        let err = get_leaf_proof_with_finalized_assumption(
            &ds,
            leaves[0].clone(),
            4,
            Duration::from_secs(1),
            CHAIN_LIMIT,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[apply(sql_data_sources)]
    async fn test_chain_ends_before_finality<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // A legacy tip, as every replayed pre-0.6 chain has: the next leaf chains onto the
        // requested one, but no deciding QC has arrived and no cert2 ever will.
        let leaves = leaf_chain(1..=3, EPOCH_REWARD_VERSION).await;
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.insert_leaf(&leaves[1]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_leaf_chain(
            &ds,
            leaves[0].clone(),
            Duration::from_secs(1),
            CHAIN_LIMIT,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        assert!(
            matches!(&err, hotshot_query_service::Error::Custom { message, .. } if message.contains("not enough leaves")),
            "{err}"
        );

        // Once the leaf carrying the deciding QC is stored, the same request succeeds.
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&leaves[2]).await.unwrap();
            tx.commit().await.unwrap();
        }
        let proof =
            get_leaf_proof_with_leaf_chain(&ds, leaves[0].clone(), Duration::MAX, CHAIN_LIMIT)
                .await
                .unwrap();
        assert_eq!(
            proof
                .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                    LEAF_CHAIN_EPOCH_HEIGHT
                )))
                .await
                .unwrap(),
            leaves[0]
        );
    }

    #[apply(sql_data_sources)]
    async fn test_header_proof<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Construct a chain of leaves, plus the corresponding block Merkle tree at each leaf.
        let leaves = leaf_chain(0..=2, EPOCH_VERSION).await;
        let mts = leaves
            .iter()
            .scan(
                BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT),
                |mt, leaf| {
                    assert_eq!(mt.commitment(), leaf.header().block_merkle_tree_root());
                    let item = mt.clone();
                    mt.push(leaf.block_hash()).unwrap();
                    Some(item)
                },
            )
            .collect::<Vec<_>>();

        // Save all those objects in the DB.
        {
            let mut tx = ds.write().await.unwrap();
            for (leaf, mt) in leaves.iter().zip(&mts) {
                tx.insert_leaf(leaf).await.unwrap();

                if leaf.height() > 0 {
                    let merkle_path = mt.lookup(leaf.height() - 1).expect_ok().unwrap().1;
                    UpdateStateData::<SeqTypes, BlockMerkleTree, _>::insert_merkle_nodes(
                        &mut tx,
                        merkle_path,
                        ToTraversalPath::<{ BlockMerkleTree::ARITY }>::to_traversal_path(
                            &(leaf.height() - 1),
                            BLOCK_MERKLE_TREE_HEIGHT,
                        ),
                        leaf.height(),
                    )
                    .await
                    .unwrap();
                    UpdateStateData::<SeqTypes, BlockMerkleTree, _>::set_last_state_height(
                        &mut tx,
                        leaf.height() as usize,
                    )
                    .await
                    .unwrap();
                }
            }
            tx.commit().await.unwrap();
        }

        // Test happy path.
        for (root, mt) in mts.iter().enumerate().skip(1) {
            for (height, leaf) in leaves.iter().enumerate().take(root) {
                tracing::info!(root, height, "test happy path");
                let proof =
                    get_header_proof(&ds, root as u64, BlockId::Number(height), Duration::MAX)
                        .await
                        .unwrap();
                assert_eq!(proof.verify_ref(mt.commitment()).unwrap(), leaf.header());
            }
        }

        // Test unknown leaf.
        let err = get_header_proof(&ds, 5, BlockId::Number(4), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        // Test height >= root.
        let err = get_header_proof(&ds, 1, BlockId::Number(1), Duration::MAX)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }

    // The light-weight block tree forgets all but its last leaf.
    type FullTree = SHA3MerkleTree<Commitment<Header>>;

    fn fake_tree(num_leaves: u64) -> FullTree {
        FullTree::from_elems(
            Some(BLOCK_MERKLE_TREE_HEIGHT),
            (0..num_leaves).map(|i| Commitment::<Header>::from_raw([i as u8 + 1; 32])),
        )
        .unwrap()
    }

    fn lookup(tree: &FullTree, pos: u64) -> BlockMerkleProof {
        tree.lookup(pos).expect_ok().unwrap().1
    }

    /// Rebuilding from `head_leaves` leaves matches the tree of `r` leaves for every `r` in `rs`.
    fn check_rebuild(head_leaves: u64, rs: impl IntoIterator<Item = u64>) {
        let head = fake_tree(head_leaves);
        for r in rs {
            let tree = fake_tree(r);
            let frontier = lookup(&head, r - 1);
            for i in 0..r {
                let proof = rebuild_block_proof(r, &frontier, &lookup(&head, i)).unwrap();
                assert_eq!(proof, lookup(&tree, i), "r={r} i={i}");
                assert!(
                    BlockMerkleTree::verify(tree.commitment(), i, &proof)
                        .unwrap()
                        .is_ok()
                );
            }
        }
    }

    #[test]
    fn test_rebuild_block_proof_matches_snapshot() {
        check_rebuild(100, [2, 4, 5, 10, 26, 28, 50, 99]);
    }

    #[test]
    fn test_rebuild_block_proof_last_leaf() {
        let head = fake_tree(40);
        let tree = fake_tree(13);
        let proof = rebuild_block_proof(13, &lookup(&head, 12), &lookup(&head, 12)).unwrap();
        assert_eq!(proof, lookup(&tree, 12));
    }

    #[test]
    fn test_rebuild_block_proof_full_subtree() {
        check_rebuild(100, [3, 9, 27, 81]);
    }

    #[test]
    fn test_rebuild_block_proof_single_leaf() {
        check_rebuild(5, [1]);
    }

    #[test]
    fn test_rebuild_block_proof_wrong_frontier() {
        let head = fake_tree(40);
        let err = rebuild_block_proof(13, &lookup(&head, 11), &lookup(&head, 3)).unwrap_err();
        assert!(err.to_string().contains("frontier"), "{err:#}");
    }

    /// A data source with `num_leaves` headers, state at every height, and state below `pruned`
    /// collected. Returns the data source and the block tree at each height. The storage guard
    /// keeps the database alive.
    async fn pruned_data_source<D: TestableSqlDataSource>(
        num_leaves: usize,
        pruned: u64,
    ) -> (impl Sized, D, Vec<BlockMerkleTree>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        let leaves = leaf_chain(0..num_leaves as u64, EPOCH_VERSION).await;
        let mts = store_leaves_and_state(&ds, &leaves, num_leaves as u64).await;

        let cfg =
            PrunerCfg::default().with_state_tables(vec![BlockMerkleTree::state_type().into()]);
        D::prune_state_below(&ds, pruned, &cfg).await.unwrap();
        (storage, ds, mts)
    }

    /// Store `leaves`, which start at height 0, and the block Merkle state at each of their heights
    /// below `state_end`. Returns the block tree at each height.
    pub(in crate::api) async fn store_leaves_and_state<D: TestableSqlDataSource>(
        ds: &D,
        leaves: &[LeafQueryData<SeqTypes>],
        state_end: u64,
    ) -> Vec<BlockMerkleTree> {
        let mts = leaves
            .iter()
            .scan(
                BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT),
                |mt, leaf| {
                    let item = mt.clone();
                    mt.push(leaf.block_hash()).unwrap();
                    Some(item)
                },
            )
            .collect::<Vec<_>>();

        let mut tx = ds.write().await.unwrap();
        for (leaf, mt) in leaves.iter().zip(&mts) {
            tx.insert_leaf(leaf).await.unwrap();
            if (1..state_end).contains(&leaf.height()) {
                let merkle_path = mt.lookup(leaf.height() - 1).expect_ok().unwrap().1;
                UpdateStateData::<SeqTypes, BlockMerkleTree, _>::insert_merkle_nodes(
                    &mut tx,
                    merkle_path,
                    ToTraversalPath::<{ BlockMerkleTree::ARITY }>::to_traversal_path(
                        &(leaf.height() - 1),
                        BLOCK_MERKLE_TREE_HEIGHT,
                    ),
                    leaf.height(),
                )
                .await
                .unwrap();
                UpdateStateData::<SeqTypes, BlockMerkleTree, _>::set_last_state_height(
                    &mut tx,
                    leaf.height() as usize,
                )
                .await
                .unwrap();
            }
        }
        tx.commit().await.unwrap();
        mts
    }

    /// The height of the first 0.8 leaf in [`inclusion_data_source`].
    const FIRST_BOUND_HEIGHT: usize = 4;

    /// A data source with leaves 0 to 12, of which those from [`FIRST_BOUND_HEIGHT`] on are 0.8,
    /// the block Merkle state below `state_end`, and a cert2 for each height in `cert2_heights`.
    /// Only the justify QCs of the 0.8 leaves have signatures, so tests compare leaves without QCs.
    async fn inclusion_data_source<D: TestableSqlDataSource>(
        state_end: u64,
        cert2_heights: &[u64],
    ) -> (D::Storage, D, Vec<LeafQueryData<SeqTypes>>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        let signatures = slh_dsa_signatures();
        let leaves = custom_leaf_chain_with_upgrade(
            0..=12,
            FIRST_BOUND_HEIGHT as u64,
            Upgrade::new(TIMEOUT_EPOCH_VERSION, SLH_DSA_VERSION),
            |proposal| {
                if proposal.block_header.version() >= SLH_DSA_VERSION {
                    proposal.justify_qc.signatures = Some(signatures.clone());
                }
            },
        )
        .await;
        store_leaves_and_state(&ds, &leaves, state_end).await;

        let mut tx = ds.write().await.unwrap();
        for &height in cert2_heights {
            let cert2 = cert2_for_leaf(&leaves[height as usize]);
            tx.insert_cert2(height, cert2).await.unwrap();
        }
        tx.commit().await.unwrap();
        (storage, ds, leaves)
    }

    /// The leaf a client trusts is honored at any distance, and before a cert2 that is nearer.
    #[apply(sql_data_sources)]
    async fn test_inclusion_under_finalized_leaf<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let cert2_heights = (0..=12).collect::<Vec<_>>();
        let (_storage, ds, leaves) = inclusion_data_source::<D>(13, &cert2_heights).await;
        const CHAIN_LIMIT: usize = 2;

        for height in 0..12 {
            for finalized in height + 1..=12 {
                let proof = get_leaf_proof_with_inclusion(
                    &ds,
                    leaves[height].clone(),
                    Some(finalized),
                    Duration::MAX,
                    CHAIN_LIMIT,
                )
                .await
                .unwrap();

                // The last leaf before 0.8 is the first one that a header commits to.
                let bound = height + 1 >= FIRST_BOUND_HEIGHT;
                let quorum = AlwaysTrueQuorum::new(LEAF_CHAIN_EPOCH_HEIGHT);
                let hint = match proof.proof() {
                    FinalityProof::Assumption if finalized == height + 1 => {
                        LeafProofHint::Assumption(leaves[finalized].leaf())
                    },
                    FinalityProof::Inclusion { anchor: None, .. }
                        if bound && finalized > height + 1 =>
                    {
                        LeafProofHint::Assumption(leaves[finalized].leaf())
                    },
                    FinalityProof::NewProtocol { .. } if !bound && finalized > height + 1 => {
                        LeafProofHint::Quorum(&quorum)
                    },
                    proof => panic!("leaf {height} under {finalized}: unexpected {proof:?}"),
                };
                let proven = proof.verify(hint).await.unwrap();
                assert_eq!(proven.leaf(), leaves[height].leaf());
            }
        }
    }

    /// A client that looks up a leaf by hash may trust only leaves below it.
    #[apply(sql_data_sources)]
    async fn test_inclusion_ignores_finalized_leaf_not_above<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let (_storage, ds, leaves) = inclusion_data_source::<D>(13, &[9]).await;
        for finalized in [Some(0), Some(8), None] {
            let proof = get_leaf_proof_with_inclusion(
                &ds,
                leaves[8].clone(),
                finalized,
                Duration::MAX,
                CHAIN_LIMIT,
            )
            .await
            .unwrap();
            assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        }
    }

    #[apply(sql_data_sources)]
    async fn test_inclusion_under_distant_cert2<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let (_storage, ds, leaves) = inclusion_data_source::<D>(13, &[2, 12]).await;
        let quorum = AlwaysTrueQuorum::new(LEAF_CHAIN_EPOCH_HEIGHT);
        let prove = |height: usize, chain_limit| {
            get_leaf_proof_with_inclusion(
                &ds,
                leaves[height].clone(),
                None,
                Duration::from_secs(1),
                chain_limit,
            )
        };

        for height in FIRST_BOUND_HEIGHT - 1..=8 {
            let proof = prove(height, 3).await.unwrap();
            let FinalityProof::Inclusion {
                anchor: Some(anchor),
                ..
            } = proof.proof()
            else {
                panic!("leaf {height}: unexpected {:?}", proof.proof());
            };
            assert_eq!(anchor.leaf.commit(), leaves[12].leaf().commit());
            assert!(leaves[12].leaf().justify_qc().signatures.is_some());
            assert!(anchor.leaf.has_digest_form(), "the anchor is stripped");
            let proven = proof.verify(LeafProofHint::Quorum(&quorum)).await.unwrap();
            assert_eq!(proven.leaf(), leaves[height].leaf());
        }

        // A cert2 within the limit gives today's proof.
        let proof = prove(9, 3).await.unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
        // No header is under the block Merkle root of the leaf right after it.
        let proof = prove(11, 1).await.unwrap();
        assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));

        // No header commits to an older leaf, which has no proof under a distant cert2.
        let (_storage, ds, leaves) = inclusion_data_source::<D>(13, &[12]).await;
        let err = get_leaf_proof_with_inclusion(
            &ds,
            leaves[FIRST_BOUND_HEIGHT - 2].clone(),
            None,
            Duration::from_secs(1),
            3,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    /// The client accepts no anchor from an epoch after the leaf's.
    #[apply(sql_data_sources)]
    async fn test_no_inclusion_under_cert2_of_later_epoch<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let (_storage, ds, leaves) = inclusion_data_source::<D>(13, &[]).await;
        let mut cert2 = cert2_for_leaf(&leaves[12]);
        cert2.data.epoch += 1;
        let mut tx = ds.write().await.unwrap();
        tx.insert_cert2(12, cert2).await.unwrap();
        tx.commit().await.unwrap();

        let err = get_leaf_proof_with_inclusion(
            &ds,
            leaves[FIRST_BOUND_HEIGHT].clone(),
            None,
            Duration::from_secs(1),
            3,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    /// A node that stripped an epoch has neither the signatures of a leaf in it nor the leaf's cert2.
    /// It still proves the leaf by hashes: under a later leaf that the client trusts, or under the
    /// last block of the epoch, whose cert2 it keeps whole.
    #[apply(sql_data_sources)]
    async fn test_inclusion_of_stripped_leaves<D: TestableSqlDataSource + Debug>(
        _d: PhantomData<D>,
    ) {
        const EPOCH_HEIGHT: u64 = 10;
        let (storage, ds, leaves) = inclusion_data_source::<D>(13, &[]).await;
        let signed_cert2 = |height: usize| {
            let mut cert2 = cert2_for_leaf(&leaves[height]);
            cert2.signatures = Some(slh_dsa_signatures());
            cert2
        };
        let boundary = signed_cert2(EPOCH_HEIGHT as usize);
        let mut tx = ds.write().await.unwrap();
        for height in FIRST_BOUND_HEIGHT..EPOCH_HEIGHT as usize {
            let cert2 = signed_cert2(height);
            tx.insert_cert2(height as u64, cert2).await.unwrap();
        }
        tx.insert_cert2(EPOCH_HEIGHT, boundary.clone())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let db = D::connect(&D::tmp_options(&storage), StorageConnectionType::Query)
            .await
            .unwrap();
        D::strip_signatures(&db, EPOCH_HEIGHT).await.unwrap();

        // No chain of leaves is long enough to reach the boundary from the leaves below.
        const CHAIN_LIMIT: usize = 2;
        let api_state = ApiState::new(future::pending());
        let node = NodeApiStateImpl::new(Arc::new(StorageState::new(ds, api_state)))
            .with_small_object_range_limit(CHAIN_LIMIT.try_into().unwrap());
        for height in FIRST_BOUND_HEIGHT..EPOCH_HEIGHT as usize - CHAIN_LIMIT {
            let prove = |finalized| {
                let query = v1::LeafQuery::Height(height as u64);
                v1::LightClientApi::get_leaf_proof(&node, query, finalized, true)
            };

            let proof = prove(Some(12)).await.unwrap();
            assert!(matches!(
                proof.proof(),
                FinalityProof::Inclusion { anchor: None, .. }
            ));
            let hint = LeafProofHint::assumption(leaves[12].leaf());
            let proven = proof.verify(hint).await.unwrap();
            assert!(proven.leaf().has_digest_form(), "leaf {height} is stripped");
            assert_eq!(proven.hash(), leaves[height].hash());

            let proof = prove(None).await.unwrap();
            let FinalityProof::Inclusion {
                anchor: Some(anchor),
                ..
            } = proof.proof()
            else {
                panic!("leaf {height}: unexpected {:?}", proof.proof());
            };
            assert_eq!(anchor.cert2, boundary, "with its signatures");
            let quorum = AlwaysTrueQuorum::new(EPOCH_HEIGHT);
            let proven = proof.verify(LeafProofHint::Quorum(&quorum)).await.unwrap();
            assert_eq!(proven.hash(), leaves[height].hash());

            let err = v1::HotShotAvailabilityApi::get_cert2(&node, height as u64)
                .await
                .unwrap_err();
            assert!(
                matches!(err.downcast_ref(), Some(AvailabilityError::Stripped(_))),
                "{err:#}"
            );
        }
    }

    /// Near the head, where the block Merkle state is not stored yet, a chain of leaves still
    /// connects the leaf to the one the client trusts.
    #[apply(sql_data_sources)]
    async fn test_inclusion_without_state_at_finalized_leaf<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let (_storage, ds, leaves) = inclusion_data_source::<D>(9, &[8, 12]).await;
        let prove = |chain_limit| {
            get_leaf_proof_with_inclusion(
                &ds,
                leaves[7].clone(),
                Some(11),
                Duration::from_secs(1),
                chain_limit,
            )
        };

        let proof = prove(4).await.unwrap();
        assert!(matches!(proof.proof(), FinalityProof::Assumption));
        let hint = LeafProofHint::assumption(leaves[11].leaf());
        assert_eq!(proof.verify(hint).await.unwrap().leaf(), leaves[7].leaf());

        // Further away there is no proof under the trusted leaf, and the client gets no other.
        let err = prove(3).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[apply(sql_data_sources)]
    async fn test_header_proof_pruned_root<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let num_leaves = 40;
        let (_storage, ds, mts) = pruned_data_source::<D>(num_leaves, 30).await;

        // Roots below the pruned height are rebuilt from the newest snapshot.
        for root in [1, 2, 4, 10, 13, 27, 28] {
            for height in 0..root {
                let proof = get_header_proof(
                    &ds,
                    root as u64,
                    BlockId::Number(height),
                    Duration::from_secs(10),
                )
                .await
                .unwrap();
                proof.verify(mts[root].commitment()).unwrap();
            }
        }
    }

    #[apply(sql_data_sources)]
    async fn test_header_proof_request_matches_http<D>(_d: PhantomData<D>)
    where
        D: TestableSqlDataSource + AsRef<D::SqlStorage>,
        D::SqlStorage: RequestStorage,
    {
        let (_storage, ds, mts) = pruned_data_source::<D>(40, 30).await;
        let storage: &D::SqlStorage = ds.as_ref();

        // Roots below the pruned height are rebuilt; roots at or above it have a stored snapshot.
        for root in [3, 27, 31, 39] {
            for height in 0..root {
                let http = get_header_proof(
                    &ds,
                    root as u64,
                    BlockId::Number(height),
                    Duration::from_secs(10),
                )
                .await
                .unwrap();
                let requested = storage
                    .get_header_proof(root as u64, height as u64)
                    .await
                    .unwrap();
                assert_eq!(requested, http, "root {root}, height {height}");
                requested.verify(mts[root].commitment()).unwrap();
            }
        }

        // An unknown header is an error.
        storage.get_header_proof(100, 50).await.unwrap_err();
        // A height at or above the root is an error.
        storage.get_header_proof(5, 5).await.unwrap_err();
    }

    #[apply(sql_data_sources)]
    async fn test_header_proof_root_beyond_head_fails<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let (_storage, ds, _) = pruned_data_source::<D>(10, 5).await;
        // The state at the head height is stored; beyond it there is no snapshot to rebuild from.
        let err = get_header_proof(&ds, 20, BlockId::Number(3), Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    #[apply(sql_data_sources)]
    async fn test_namespace_proof<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let storage = D::create_storage().await;
        let ds = D::create(D::persistence_options(&storage), Default::default(), false)
            .await
            .unwrap();

        // Construct a chain of blocks.
        let client = TestClient::default();
        let leaves = join_all((0..=2).map(|i| client.leaf(i))).await;
        let payloads = join_all((0..=2).map(|i| client.payload(i))).await;
        let vid_commons = join_all((0..=2).map(|i| client.vid_common(i))).await;

        // Save all those objects in the DB.
        {
            let mut tx = ds.write().await.unwrap();
            for (leaf, payload, vid_common) in izip!(&leaves, &payloads, &vid_commons) {
                tx.insert_leaf(leaf).await.unwrap();
                tx.insert_block(&BlockQueryData::<SeqTypes>::new(
                    leaf.header().clone(),
                    payload.clone(),
                ))
                .await
                .unwrap();
                tx.insert_vid(
                    &VidCommonQueryData::<SeqTypes>::new(leaf.header().clone(), vid_common.clone()),
                    None,
                )
                .await
                .unwrap();
            }
            tx.commit().await.unwrap();
        }

        // Test happy path: all blocks.
        let ns = payloads[0]
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap()
            .namespace();
        let proofs = get_namespace_proof_range(&ds, 0, 3, ns.into(), Duration::MAX, 100)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 3);
        for (leaf, proof) in leaves.iter().zip(proofs) {
            proof.verify(leaf.header(), ns).unwrap();
        }

        // Test happy path: subset.
        let tx = payloads[1]
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap();
        let ns = tx.namespace();
        let proofs = get_namespace_proof_range(&ds, 1, 2, ns.into(), Duration::MAX, 100)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].verify(leaves[1].header(), ns).unwrap(), [tx]);

        // Test missing data in range.
        let err = get_namespace_proof_range(&ds, 0, 4, ns.into(), Duration::from_secs(1), 100)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        // Test invalid range.
        let err = get_namespace_proof_range(&ds, 1, 0, ns.into(), Duration::from_secs(1), 100)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert!(
            err.to_string().contains("requested empty interval"),
            "{err:#}"
        );

        // Test large range.
        let err = get_namespace_proof_range(&ds, 0, 10_000, ns.into(), Duration::from_secs(1), 100)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert!(err.to_string().contains("exceeds maximum size"), "{err:#}");
    }

    const NOT_FOUND: axum::http::StatusCode = axum::http::StatusCode::NOT_FOUND;
    const GONE: axum::http::StatusCode = axum::http::StatusCode::GONE;

    /// A peer with one cert2, 404ing every other height as a node does for a leaf finalized
    /// indirectly. Records the heights it is asked for.
    async fn serve_cert2(
        cert2: espresso_types::Certificate2<SeqTypes>,
    ) -> (TrustedQueryServiceProvider, Arc<Mutex<Vec<u64>>>) {
        let requested = Arc::new(Mutex::new(Vec::new()));
        let seen = requested.clone();
        let router = Router::new().route(
            "/availability/cert2/{height}",
            get(move |headers: HeaderMap, Path(height): Path<u64>| {
                seen.lock().unwrap().push(height);
                let served = (height == cert2.data.block_number).then(|| cert2.clone());
                async move {
                    respond(
                        &headers,
                        served.ok_or_else(|| ServerError {
                            status: axum::http::StatusCode::NOT_FOUND,
                            message: format!("no cert2 at height {height}"),
                        }),
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let provider = TrustedQueryServiceProvider::new(format!("http://{addr}").parse().unwrap());
        (provider, requested)
    }

    /// A peer serving `cert2` over the catchup route at every height, or answering with the status
    /// `without` when it has none. Records the heights it is asked for.
    async fn serve_catchup_cert2(
        cert2: Option<espresso_types::Certificate2<SeqTypes>>,
        without: axum::http::StatusCode,
    ) -> (QueryServiceClient, Arc<Mutex<Vec<u64>>>) {
        let requested = Arc::new(Mutex::new(Vec::new()));
        let seen = requested.clone();
        let router = Router::new().route(
            "/catchup/{height}/cert2",
            get(move |headers: HeaderMap, Path(height): Path<u64>| {
                seen.lock().unwrap().push(height);
                let served = cert2.clone();
                async move {
                    respond(
                        &headers,
                        served.ok_or_else(|| ServerError {
                            status: without,
                            message: format!("no cert2 available for height {height}"),
                        }),
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = QueryServiceClient::new(format!("http://{addr}").parse().unwrap());
        (client, requested)
    }

    /// A proof no stored cert2 can complete asks the peers for one. The peer 404s the requested
    /// height itself, so recovery has to reach a descendant.
    #[apply(sql_data_sources)]
    async fn test_cert2_recovery_from_peer<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let leaves = leaf_chain(1..=4, NEW_PROTOCOL_VERSION).await;
        let (peer, requested) = serve_cert2(cert2_for_leaf(&leaves[1])).await;

        // Once with no cert2 stored, once with one stored too far past the requested leaf.
        for stored_out_of_limit in [false, true] {
            requested.lock().unwrap().clear();
            let storage = D::create_storage().await;
            let ds = D::on_request_data_source(
                &storage,
                Provider::default().with_cert2_provider(peer.clone()),
            )
            .await
            .unwrap();
            {
                let mut tx = ds.write().await.unwrap();
                for leaf in &leaves {
                    tx.insert_leaf(leaf).await.unwrap();
                }
                if stored_out_of_limit {
                    tx.insert_cert2(leaves[3].height(), cert2_for_leaf(&leaves[3]))
                        .await
                        .unwrap();
                }
                tx.commit().await.unwrap();
            }

            let err = get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::from_secs(1), 2)
                .await
                .unwrap_err();
            assert_eq!(err.status(), StatusCode::NOT_FOUND);

            timeout(Duration::from_secs(30), async {
                loop {
                    let mut tx = ds.read().await.unwrap();
                    let stored: Option<espresso_types::Certificate2<SeqTypes>> =
                        tx.load_cert2(leaves[1].height()).await.unwrap();
                    if stored.is_some() {
                        break;
                    }
                    drop(tx);
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("descendant cert2 was not recovered from the peer");

            let asked = requested.lock().unwrap().clone();
            assert_eq!(
                asked,
                [1, 2],
                "the walk did not stop at the first cert2 it found"
            );

            let proof =
                get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::from_secs(1), 2)
                    .await
                    .unwrap();
            assert_eq!(
                proof
                    .verify(LeafProofHint::Quorum(&AlwaysTrueQuorum::new(
                        LEAF_CHAIN_EPOCH_HEIGHT
                    )))
                    .await
                    .unwrap(),
                leaves[0]
            );
        }
    }

    /// Recovery stops at `chain_limit` past the requested leaf, even with a cert2 just beyond.
    #[apply(sql_data_sources)]
    async fn test_cert2_recovery_stops_at_the_window<D: TestableSqlDataSource>(_d: PhantomData<D>) {
        let leaves = leaf_chain(1..=4, NEW_PROTOCOL_VERSION).await;
        // The only cert2 the peer has is one leaf beyond what a `chain_limit` of 2 may reach.
        let (peer, requested) = serve_cert2(cert2_for_leaf(&leaves[3])).await;

        let storage = D::create_storage().await;
        let ds = D::on_request_data_source(&storage, Provider::default().with_cert2_provider(peer))
            .await
            .unwrap();
        {
            let mut tx = ds.write().await.unwrap();
            for leaf in &leaves {
                tx.insert_leaf(leaf).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        let err = get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::from_secs(1), 2)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        // Nothing answers, so the walk runs the whole window and then stops.
        timeout(Duration::from_secs(30), async {
            while !(1..=3).all(|h| requested.lock().unwrap().contains(&h)) {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("recovery did not reach every height within the limit");
        sleep(Duration::from_secs(1)).await;
        let asked = requested.lock().unwrap().clone();
        assert!(
            asked.iter().all(|h| (1..=3).contains(h)),
            "recovery reached past the limit: {asked:?}"
        );
    }

    /// A cert2 this node stripped is not asked for again to complete a proof.
    #[apply(sql_data_sources)]
    async fn test_cert2_recovery_skips_stripped_heights<D: TestableSqlDataSource>(
        _d: PhantomData<D>,
    ) {
        let leaves = leaf_chain(1..=4, NEW_PROTOCOL_VERSION).await;
        let (peer, requested) = serve_cert2(cert2_for_leaf(&leaves[2])).await;
        let storage = D::create_storage().await;
        let ds = D::on_request_data_source(&storage, Provider::default().with_cert2_provider(peer))
            .await
            .unwrap();
        let mut tx = ds.write().await.unwrap();
        for leaf in &leaves {
            tx.insert_leaf(leaf).await.unwrap();
        }
        tx.commit().await.unwrap();
        let db = D::connect(&D::tmp_options(&storage), StorageConnectionType::Query)
            .await
            .unwrap();
        let stripped = StrippedHeight {
            first_height: 1,
            height: 2,
            epoch_height: 100,
        };
        D::set_stripped_height(&db, stripped).await.unwrap();

        let err = get_leaf_proof_with_cert2(&ds, leaves[0].clone(), Duration::from_secs(1), 2)
            .await
            .unwrap_err();
        assert_eq!(err.status(), StatusCode::NOT_FOUND);

        timeout(Duration::from_secs(30), async {
            while requested.lock().unwrap().is_empty() {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("no cert2 was asked for");
        assert_eq!(*requested.lock().unwrap(), [3]);
    }

    #[tokio::test]
    async fn test_fallback_client_asks_every_peer_for_cert2() {
        let leaves = leaf_chain(1..=2, NEW_PROTOCOL_VERSION).await;
        let cert2 = cert2_for_leaf(&leaves[1]);
        let height = leaves[1].height();

        let mut peers = Vec::new();
        let mut requests = Vec::new();
        for holds_cert2 in [false, false, false, false, true] {
            let (peer, requested) =
                serve_catchup_cert2(holds_cert2.then(|| cert2.clone()), NOT_FOUND).await;
            peers.push(peer);
            requests.push(requested);
        }
        let client = FallbackClient::new(peers).unwrap();

        assert_eq!(client.cert2(height).await.unwrap(), Some(cert2));
        for (i, requested) in requests.iter().enumerate() {
            assert_eq!(
                *requested.lock().unwrap(),
                [height],
                "peer {i} was not asked exactly once"
            );
        }
    }

    /// A cert2 is absent when every peer lacks it, also if some of them deleted it.
    #[tokio::test]
    async fn test_fallback_client_takes_a_deleted_cert2_as_absent() {
        let mut peers = Vec::new();
        for status in [NOT_FOUND, GONE, GONE] {
            peers.push(serve_catchup_cert2(None, status).await.0);
        }
        let client = FallbackClient::new(peers).unwrap();
        assert_eq!(client.cert2(3).await.unwrap(), None);
    }
}
