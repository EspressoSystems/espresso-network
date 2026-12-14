//! Following the state after the store's newest heights, which catchup serves.
//!
//! Consensus sends the store the state after each block it decides: the frontier of the block
//! tree, the chain config and the reward balances the block changed. The follower turns it into
//! the state the store keeps for catchup. It applies the reward changes to the balances after
//! the height before, and checks the frontier, the chain config and the balances against the
//! height's header. A height without a sent state, or whose sent state does not check out, takes
//! the state from a peer's catchup service instead, checked the same way. So does a store that
//! keeps no state yet, unless it starts at genesis, whose state the genesis file gives.
//!
//! The fee balances do not change under the new protocol, so the store keeps one set. A header
//! whose fee root is not that set's takes the fee balances from a peer.
//!
//! The API services of a deployment share the work through one lease, so one of them follows at
//! a time.

use std::{collections::HashMap, convert::Infallible, sync::Arc, time::Duration};

use anyhow::{Context, bail, ensure};
use ark_serialize::CanonicalDeserialize;
use committable::Committable;
use either::Either;
use espresso_api::proto::{
    self, GetCatchupBlocksFrontierRequest, GetCatchupChainConfigRequest,
    GetCatchupFeeBalancesRequest, GetCatchupRewardMerkleTreeV2Request, advz_merkle_node::Node,
    catchup_service_client::CatchupServiceClient,
};
use espresso_types::{
    BlockMerkleTree, ChainConfig, ChainId, FEE_MERKLE_TREE_HEIGHT, FeeMerkleCommitment,
    FeeMerkleTree, Header,
    v0_3::RewardAmount,
    v0_4::{REWARD_MERKLE_TREE_V2_HEIGHT, RewardAccountV2, RewardMerkleTreeV2},
};
use futures::{FutureExt, StreamExt};
use hotshot_types::data::BlockNumber;
use jf_merkle_tree_compat::{
    ForgetableMerkleTreeScheme, MerkleTreeScheme, UniversalMerkleTreeScheme,
    prelude::{MerkleNode, MerkleProof},
};
use store_api::{
    BlockState, BlocksFrontier, FeeBalances, KEPT_STATES, RewardBalances, StateRow, Store,
};
use tagged_base64::TaggedBase64;
use tokio::time::sleep;

use crate::repair::peers::{Peer, Peers};

/// The lease the API services of a deployment follow the state under.
const LEASE: &str = "repair/state";

/// How long the lease lasts; the follower renews it with each height.
const LEASE_TTL: Duration = Duration::from_secs(60);

/// The least time between two passes.
const PASS_INTERVAL: Duration = Duration::from_secs(1);

/// How long to wait before following the store's changes again after they ended or failed.
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);

/// How long to wait after a height whose state no one had before trying it again.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// The largest answer taken from a peer, above the reward tree of millions of accounts.
const MAX_ANSWER_SIZE: usize = 256 << 20;

/// What the state starts from at genesis, from the genesis file.
#[derive(Clone, Debug)]
pub struct GenesisState {
    pub fee_balances: FeeBalances,
    pub chain_config: ChainConfig,
}

/// Follows the state after the store's newest heights.
pub struct StateFollower {
    store: Arc<dyn Store>,
    peers: Arc<Peers>,
    genesis: GenesisState,

    /// Who this follower is among the API services of the deployment.
    holder: String,

    /// The state after the newest height followed, to apply the next height's changes to.
    current: Option<Current>,
}

/// The state after a height that the next height's changes apply to.
struct Current {
    height: u64,

    /// The height whose reward balances are those after `height`.
    rewards_at: u64,

    /// The v2 reward balances after `height`, unless its header has a v1 reward root.
    rewards: Option<Rewards>,

    /// The root of the fee balances the store keeps, if it keeps any.
    fee_root: Option<FeeMerkleCommitment>,
}

struct Rewards {
    balances: HashMap<RewardAccountV2, RewardAmount>,
    tree: RewardMerkleTreeV2,
}

/// The state after a height, checked against its header, ready to store.
struct Checked {
    row: StateRow,
    rewards: Rewarded,

    /// The fee balances, if they are not those the store keeps.
    fee_balances: Option<(FeeBalances, FeeMerkleCommitment)>,
}

/// How the reward balances after a height came about.
enum Rewarded {
    /// They are those after the height before.
    Unchanged,

    /// The height's header has a v1 reward root, so there are no v2 balances.
    V1,

    /// The height's changes were applied to the balances of [`Current`].
    Applied,

    New(Rewards),
}

impl StateFollower {
    pub fn new(
        store: Arc<dyn Store>,
        peers: Arc<Peers>,
        genesis: GenesisState,
        holder: String,
    ) -> Self {
        Self {
            store,
            peers,
            genesis,
            holder,
            current: None,
        }
    }

    /// Follows the state whenever the store changes, at most once per [`PASS_INTERVAL`], for
    /// good.
    pub async fn run(mut self) -> Infallible {
        loop {
            if let Err(err) = self.follow().await {
                tracing::warn!("following the store failed: {err:#}");
            }
            sleep(RESUBSCRIBE_DELAY).await;
        }
    }

    /// Makes a pass at once, and again after changes, until the store's changes end.
    async fn follow(&mut self) -> anyhow::Result<()> {
        let mut changes = self.store.changes().await?;
        loop {
            let delay = match self.pass().await {
                Ok(()) => PASS_INTERVAL,
                Err(err) => {
                    tracing::warn!("following the state failed: {err:#}");
                    RETRY_DELAY
                },
            };
            sleep(delay).await;
            // The changes that came meanwhile are one change.
            let mut changed = false;
            while let Some(change) = changes.next().now_or_never() {
                match change {
                    Some(()) => changed = true,
                    None => return Ok(()),
                }
            }
            if !changed && changes.next().await.is_none() {
                return Ok(());
            }
        }
    }

    /// Follows the state up to the store's newest height, while this follower holds the lease.
    ///
    /// A failure forgets the state it continued from, which the next pass reads from the store
    /// again.
    pub(crate) async fn pass(&mut self) -> anyhow::Result<()> {
        let Some(newest) = self.store.bounds().await?.newest.map(|h| *h) else {
            return Ok(());
        };
        if !self.leased().await? {
            return Ok(());
        }
        let stored = self.store.newest_state_row().await?.map(|(h, _)| *h);
        let mut current = match self.current.take() {
            Some(current) if Some(current.height) == stored => current,
            _ => match self.start(newest).await? {
                Some(current) => current,
                None => return Ok(()),
            },
        };
        // Heights more than `KEPT_STATES` behind are forgotten as soon as they are stored.
        if newest.saturating_sub(current.height) > KEPT_STATES {
            self.jump(&mut current, newest).await?;
        }
        while current.height < newest && self.leased().await? {
            if !self.advance(&mut current).await? {
                break;
            }
        }
        self.current = Some(current);
        Ok(())
    }

    async fn leased(&self) -> anyhow::Result<bool> {
        let held = self.store.lease(LEASE, &self.holder, LEASE_TTL).await?;
        if !held {
            tracing::debug!("another API service follows the state");
        }
        Ok(held)
    }

    /// The state to continue from: the newest the store keeps, else genesis if the store starts
    /// there, else a peer's at the newest height. `None` if no peer has it.
    async fn start(&self, newest: u64) -> anyhow::Result<Option<Current>> {
        if let Some((height, row)) = self.store.newest_state_row().await? {
            return self.resume(*height, row).await.map(Some);
        }
        let mut current = Current {
            height: 0,
            rewards_at: 0,
            rewards: None,
            fee_root: None,
        };
        if *self.store.bounds().await?.floor == 0 {
            let header = self.header(0).await?;
            let checked = self.genesis(&header)?;
            self.save(&mut current, 0, checked).await?;
            return Ok(Some(current));
        }
        Ok(self.jump(&mut current, newest).await?.then_some(current))
    }

    /// The state the store keeps after `height`, as stored in `row`.
    async fn resume(&self, height: u64, row: StateRow) -> anyhow::Result<Current> {
        let header = self.header(height).await?;
        let rewards = match header.reward_merkle_tree_root() {
            Either::Left(_) => None,
            Either::Right(root) => {
                let balances = self
                    .store
                    .reward_balances(row.rewards_at)
                    .await?
                    .with_context(|| format!("no reward balances at {}", row.rewards_at))?;
                Some(rewards(balances, root)?)
            },
        };
        let fee_root = match self.store.fee_balances().await? {
            Some(balances) => Some(fee_tree(&balances)?.commitment()),
            None => None,
        };
        Ok(Current {
            height,
            rewards_at: *row.rewards_at,
            rewards,
            fee_root,
        })
    }

    /// Moves `current` to the state after `height` from a peer, stored. False if no peer has
    /// it.
    async fn jump(&self, current: &mut Current, height: u64) -> anyhow::Result<bool> {
        let header = self.header(height).await?;
        let checked = match self.state_from_peers(&header, current.fee_root).await {
            Ok(checked) => checked,
            Err(err) => {
                tracing::info!(height, "{err:#}");
                return Ok(false);
            },
        };
        tracing::info!(height, "took the state from a peer");
        self.save(current, height, checked).await?;
        Ok(true)
    }

    /// Moves `current` to the state after the next height, stored. False if the store lacks
    /// the height yet.
    async fn advance(&self, current: &mut Current) -> anyhow::Result<bool> {
        let height = current.height + 1;
        let Some(item) = self.store.item(BlockNumber::new(height)).await? else {
            return Ok(false);
        };
        let header = item.proposal.block_header();
        let sent = self.store.state(BlockNumber::new(height)).await?;
        let applied = match sent {
            None => Err(anyhow::anyhow!("consensus sent no state")),
            Some(sent) => apply(current, header, sent),
        };
        let mut checked = match applied {
            Ok(checked) => checked,
            Err(err) => {
                tracing::info!(height, "taking the state from a peer: {err:#}");
                self.state_from_peers(header, current.fee_root).await?
            },
        };
        if checked.fee_balances.is_none() && current.fee_root != Some(header.fee_merkle_tree_root())
        {
            checked.fee_balances = Some(self.fee_balances_from_peers(header).await?);
        }
        self.save(current, height, checked).await?;
        Ok(true)
    }

    /// The state at genesis, checked against the genesis header.
    fn genesis(&self, header: &Header) -> anyhow::Result<Checked> {
        let fees = fee_tree(&self.genesis.fee_balances)?;
        ensure!(
            fees.commitment() == header.fee_merkle_tree_root(),
            "the genesis fee balances are not the genesis header's"
        );
        let row = check_row(header, None, self.genesis.chain_config, 0)?;
        let rewards = match header.reward_merkle_tree_root() {
            Either::Left(_) => Rewarded::V1,
            Either::Right(root) => Rewarded::New(rewards(Vec::new(), root)?),
        };
        Ok(Checked {
            row,
            rewards,
            fee_balances: Some((self.genesis.fee_balances.clone(), fees.commitment())),
        })
    }

    /// Stores `checked`, the state after `height`, and moves `current` to it.
    async fn save(
        &self,
        current: &mut Current,
        height: u64,
        checked: Checked,
    ) -> anyhow::Result<()> {
        if let Some((balances, root)) = &checked.fee_balances {
            self.store.save_fee_balances(balances).await?;
            current.fee_root = Some(*root);
        }
        let changed = match checked.rewards {
            Rewarded::Unchanged => false,
            Rewarded::V1 => {
                current.rewards = None;
                false
            },
            Rewarded::Applied => true,
            Rewarded::New(rewards) => {
                current.rewards = Some(rewards);
                true
            },
        };
        let balances: Option<RewardBalances> = match (changed, &current.rewards) {
            (true, Some(rewards)) => Some(rewards.balances.iter().map(|(a, b)| (*a, *b)).collect()),
            _ => None,
        };
        self.store
            .save_chain_config(&checked.row.chain_config)
            .await?;
        self.store
            .save_state_row(BlockNumber::new(height), &checked.row, balances.as_ref())
            .await?;
        current.height = height;
        current.rewards_at = *checked.row.rewards_at;
        Ok(())
    }

    /// The state after the block of `header` from the first peer that has it.
    async fn state_from_peers(
        &self,
        header: &Header,
        fee_root: Option<FeeMerkleCommitment>,
    ) -> anyhow::Result<Checked> {
        for peer in self.peers.shuffled() {
            match self.state_from_peer(&peer, header, fee_root).await {
                Ok(checked) => return Ok(checked),
                Err(err) => tracing::debug!(%peer, height = header.height(), "{err:#}"),
            }
        }
        bail!("no peer has the state after height {}", header.height())
    }

    /// The state after the block of `header` from `peer`, checked against `header`. The fee
    /// balances are taken only if they are not those of `fee_root`.
    async fn state_from_peer(
        &self,
        peer: &Peer,
        header: &Header,
        fee_root: Option<FeeMerkleCommitment>,
    ) -> anyhow::Result<Checked> {
        let height = header.height();
        let mut client = client(peer);
        let frontier =
            match BlockMerkleTree::from_commitment(header.block_merkle_tree_root()).num_leaves() {
                0 => None,
                _ => {
                    let response = client
                        .get_catchup_blocks_frontier(GetCatchupBlocksFrontierRequest {
                            height: Some(height),
                        })
                        .await?
                        .into_inner();
                    Some(merkle_proof(&response.pos, &response.proof)?)
                },
            };
        let commitment = header.chain_config().commit();
        let chain_config = match self.store.chain_config(commitment).await? {
            Some(config) => config,
            None => {
                let response = client
                    .get_catchup_chain_config(GetCatchupChainConfigRequest {
                        commitment: Some(commitment.to_string()),
                    })
                    .await?
                    .into_inner();
                chain_config(response.chain_config.context("no chain config")?)?
            },
        };
        let rewards = match header.reward_merkle_tree_root() {
            Either::Left(_) => Rewarded::V1,
            Either::Right(root) => {
                let response = client
                    .get_catchup_reward_merkle_tree_v2(GetCatchupRewardMerkleTreeV2Request {
                        height: Some(height),
                    })
                    .await?
                    .into_inner();
                let balances: RewardBalances = bincode::deserialize(&response.tree)?;
                Rewarded::New(rewards(balances, root)?)
            },
        };
        let fee_balances = match fee_root == Some(header.fee_merkle_tree_root()) {
            true => None,
            false => Some(fee_balances_from(&mut client, header).await?),
        };
        Ok(Checked {
            row: check_row(header, frontier, chain_config, height)?,
            rewards,
            fee_balances,
        })
    }

    async fn fee_balances_from_peers(
        &self,
        header: &Header,
    ) -> anyhow::Result<(FeeBalances, FeeMerkleCommitment)> {
        for peer in self.peers.shuffled() {
            match fee_balances_from(&mut client(&peer), header).await {
                Ok(fees) => return Ok(fees),
                Err(err) => tracing::debug!(%peer, height = header.height(), "{err:#}"),
            }
        }
        bail!("no peer has the fees after height {}", header.height())
    }

    async fn header(&self, height: u64) -> anyhow::Result<Header> {
        let item = self
            .store
            .item(BlockNumber::new(height))
            .await?
            .with_context(|| format!("height {height} is not stored"))?;
        Ok(item.proposal.block_header().clone())
    }
}

/// The state consensus `sent` after the block of `header`, applied to `current`, the state
/// after the block before, and checked against `header`.
///
/// The reward changes are applied to `current`'s balances in place, even if they do not check
/// out, so on failure `current` is to be forgotten unless the state is taken from elsewhere.
fn apply(current: &mut Current, header: &Header, sent: BlockState) -> anyhow::Result<Checked> {
    let height = header.height();
    let (rewards_at, rewards) = match header.reward_merkle_tree_root() {
        Either::Left(_) => (height, Rewarded::V1),
        Either::Right(root) => {
            let parent = current
                .rewards
                .as_mut()
                .context("no v2 reward balances before the block")?;
            if sent.reward_changes.is_empty() && parent.tree.commitment() == root {
                (current.rewards_at, Rewarded::Unchanged)
            } else {
                for (account, amount) in sent.reward_changes {
                    parent.tree.update(account, amount)?;
                    parent.balances.insert(account, amount);
                }
                ensure!(
                    parent.tree.commitment() == root,
                    "the reward changes do not make up the header's reward root"
                );
                (height, Rewarded::Applied)
            }
        },
    };
    Ok(Checked {
        row: check_row(header, sent.frontier, sent.chain_config, rewards_at)?,
        rewards,
        fee_balances: None,
    })
}

/// The state row of `header`'s height, with `frontier` and `chain_config` checked against it.
fn check_row(
    header: &Header,
    frontier: Option<BlocksFrontier>,
    chain_config: ChainConfig,
    rewards_at: u64,
) -> anyhow::Result<StateRow> {
    let mut tree = BlockMerkleTree::from_commitment(header.block_merkle_tree_root());
    match (tree.num_leaves().checked_sub(1), &frontier) {
        (None, None) => {},
        (None, Some(_)) => bail!("a frontier of an empty block tree"),
        (Some(_), None) => bail!("no frontier of the block tree"),
        (Some(last), Some(frontier)) => {
            let elem = *frontier.elem().context("a frontier without its element")?;
            tree.remember(last, elem, frontier)
                .context("the frontier does not prove against the block root")?;
        },
    }
    ensure!(
        chain_config.commit() == header.chain_config().commit(),
        "the chain config is not the header's"
    );
    Ok(StateRow {
        frontier,
        chain_config,
        rewards_at: BlockNumber::new(rewards_at),
    })
}

/// `balances` with their tree, checked against `root`.
fn rewards(
    balances: RewardBalances,
    root: <RewardMerkleTreeV2 as MerkleTreeScheme>::Commitment,
) -> anyhow::Result<Rewards> {
    let tree = RewardMerkleTreeV2::from_kv_set(REWARD_MERKLE_TREE_V2_HEIGHT, &balances)
        .context("building the reward tree")?;
    ensure!(
        tree.commitment() == root,
        "the reward balances are not the header's"
    );
    Ok(Rewards {
        balances: balances.into_iter().collect(),
        tree,
    })
}

fn fee_tree(balances: &FeeBalances) -> anyhow::Result<FeeMerkleTree> {
    FeeMerkleTree::from_kv_set(FEE_MERKLE_TREE_HEIGHT, balances).context("building the fee tree")
}

/// The fee balances after the block of `header` from a peer's whole fee tree, checked against
/// `header`.
async fn fee_balances_from(
    client: &mut CatchupServiceClient<tonic::transport::Channel>,
    header: &Header,
) -> anyhow::Result<(FeeBalances, FeeMerkleCommitment)> {
    let response = client
        .get_catchup_fee_balances(GetCatchupFeeBalancesRequest {
            height: Some(header.height()),
        })
        .await?
        .into_inner();
    // A tree's commitment is the root it holds, not one computed from its leaves, so the
    // balances are checked by building their own tree.
    let tree: FeeMerkleTree = bincode::deserialize(&response.tree)?;
    let balances: FeeBalances = tree.iter().map(|(a, b)| (*a, *b)).collect();
    let root = header.fee_merkle_tree_root();
    ensure!(
        fee_tree(&balances)?.commitment() == root,
        "the fee balances are not the header's"
    );
    Ok((balances, root))
}

fn client(peer: &Peer) -> CatchupServiceClient<tonic::transport::Channel> {
    CatchupServiceClient::new(peer.channel.clone()).max_decoding_message_size(MAX_ANSWER_SIZE)
}

/// A chain config as the v2 API renders it.
fn chain_config(config: proto::ChainConfig) -> anyhow::Result<ChainConfig> {
    Ok(ChainConfig {
        chain_id: ChainId(config.chain_id.parse()?),
        max_block_size: config.max_block_size.into(),
        base_fee: config.base_fee.parse()?,
        fee_contract: config.fee_contract.map(|a| a.parse()).transpose()?,
        fee_recipient: config.fee_recipient.parse()?,
        stake_table_contract: config.stake_table_contract.map(|a| a.parse()).transpose()?,
    })
}

/// A Merkle proof as the v2 API renders it: its position and nodes as compressed
/// TaggedBase64 `FIELD` values.
fn merkle_proof<E, I, T, const ARITY: usize>(
    pos: &str,
    nodes: &[proto::AdvzMerkleNode],
) -> anyhow::Result<MerkleProof<E, I, T, ARITY>>
where
    E: CanonicalDeserialize + jf_merkle_tree_compat::Element,
    I: CanonicalDeserialize + jf_merkle_tree_compat::Index,
    T: CanonicalDeserialize + jf_merkle_tree_compat::NodeValue,
{
    Ok(MerkleProof {
        pos: field(pos)?,
        proof: nodes.iter().map(merkle_node).collect::<Result<_, _>>()?,
    })
}

fn merkle_node<E, I, T>(node: &proto::AdvzMerkleNode) -> anyhow::Result<MerkleNode<E, I, T>>
where
    E: CanonicalDeserialize + jf_merkle_tree_compat::Element,
    I: CanonicalDeserialize + jf_merkle_tree_compat::Index,
    T: CanonicalDeserialize + jf_merkle_tree_compat::NodeValue,
{
    Ok(
        match node.node.as_ref().context("a node without its kind")? {
            Node::Empty(_) => MerkleNode::Empty,
            Node::Branch(branch) => MerkleNode::Branch {
                value: field(&branch.value)?,
                children: branch
                    .children
                    .iter()
                    .map(|child| merkle_node(child).map(Arc::new))
                    .collect::<Result<_, _>>()?,
            },
            Node::Leaf(leaf) => MerkleNode::Leaf {
                value: field(&leaf.value)?,
                pos: field(&leaf.pos)?,
                elem: field(&leaf.elem)?,
            },
            Node::ForgottenSubtree(subtree) => MerkleNode::ForgettenSubtree {
                value: field(&subtree.value)?,
            },
        },
    )
}

fn field<T: CanonicalDeserialize>(value: &str) -> anyhow::Result<T> {
    let value: TaggedBase64 = value.parse()?;
    ensure!(value.tag() == "FIELD", "a value tagged {}", value.tag());
    Ok(T::deserialize_compressed(&*value.value())?)
}

#[cfg(test)]
mod tests;
