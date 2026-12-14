use std::sync::Arc;

use alloy::primitives::Address;
use committable::Committable;
use espresso_api::proto::{self, catchup_service_server::CatchupService};
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, ChainConfig, FeeAccount, FeeAmount, FeeMerkleTree,
    Header, NodeState, ValidatedState,
    v0_3::RewardAmount,
    v0_4::{REWARD_MERKLE_TREE_V2_HEIGHT, RewardAccountV2, RewardMerkleTreeV2},
};
use hotshot_types::{data::BlockNumber, traits::states::ValidatedState as _};
use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
use store_api::{BlockState, Item, KEPT_STATES, Parts, StateRow, Store};
use store_service::LocalStore;
use tokio::net::TcpListener;
use tonic::{Code, Request};
use url::Url;
use versions::NEW_PROTOCOL_VERSION;

use super::{GenesisState, StateFollower};
use crate::{
    catchup::Catchup,
    repair::Peers,
    tests::{http_api, item_at, memory_store},
};

/// A store with a chain from genesis and the states consensus sent follows the state to the
/// newest height, with the genesis fee balances and every reward change.
#[tokio::test]
async fn follows_the_sent_states_from_genesis() {
    let chain = Chain::new(5, |_| true).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    chain.assert_followed(&store, 4).await;
    assert_eq!(
        store.fee_balances().await.unwrap(),
        Some(chain.fees.clone())
    );
    let mut balances = store
        .reward_balances(BlockNumber::new(4))
        .await
        .unwrap()
        .unwrap();
    balances.sort();
    assert_eq!(balances, chain.balances(4));
}

/// A height that changes no reward balance refers to the balances of the height before.
#[tokio::test]
async fn shares_unchanged_reward_balances() {
    let chain = Chain::new(4, |h| h != 2).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    chain.assert_followed(&store, 3).await;
    let row = store.state_row(BlockNumber::new(2)).await.unwrap().unwrap();
    assert_eq!(*row.rewards_at, 1);
    assert_eq!(
        store.reward_balances(BlockNumber::new(2)).await.unwrap(),
        None
    );
}

/// A follower continues from the state the store keeps, as another follower left it.
#[tokio::test]
async fn resumes_from_the_stored_state() {
    let chain = Chain::new(6, |_| true).await;
    let store = memory_store();
    for block in &chain.blocks[..3] {
        block.save(&store, true).await;
    }
    chain.follower(&store, vec![]).pass().await.unwrap();
    chain.assert_followed(&store, 2).await;
    for block in &chain.blocks[3..] {
        block.save(&store, true).await;
    }
    chain.follower(&store, vec![]).pass().await.unwrap();
    chain.assert_followed(&store, 5).await;
}

/// A height without a sent state takes the state from a peer's catchup service.
#[tokio::test]
async fn takes_a_missing_state_from_a_peer() {
    let chain = Chain::new(5, |_| true).await;
    let peer = chain.followed_peer().await;
    let store = chain.store(|h| h != 3).await;
    chain.follower(&store, vec![peer]).pass().await.unwrap();
    chain.assert_followed(&store, 4).await;
}

/// A sent state whose reward changes do not make up the header's root is refused, and without
/// a peer the follower stops before it.
#[tokio::test]
async fn refuses_a_sent_state_that_does_not_match() {
    let chain = Chain::new(5, |_| true).await;
    let store = memory_store();
    for (h, block) in chain.blocks.iter().enumerate() {
        let mut block = block.clone();
        if h == 3 {
            block.state.reward_changes[0].1 = RewardAmount::from(999u64);
        }
        block.save(&store, true).await;
    }
    assert!(chain.follower(&store, vec![]).pass().await.is_err());
    chain.assert_followed(&store, 2).await;
    assert_eq!(store.state_row(BlockNumber::new(3)).await.unwrap(), None);
}

/// A sent state whose frontier does not prove against the header is refused.
#[tokio::test]
async fn refuses_a_frontier_that_does_not_match() {
    let chain = Chain::new(5, |_| true).await;
    let store = memory_store();
    for (h, block) in chain.blocks.iter().enumerate() {
        let mut block = block.clone();
        if h == 3 {
            block.state.frontier = chain.blocks[2].state.frontier.clone();
        }
        block.save(&store, true).await;
    }
    assert!(chain.follower(&store, vec![]).pass().await.is_err());
    assert_eq!(
        store.newest_state_row().await.unwrap().map(|(h, _)| *h),
        Some(2)
    );
}

/// A peer whose state does not check against the header is not taken from.
#[tokio::test]
async fn refuses_a_peer_state_that_does_not_match() {
    let chain = Chain::new(5, |_| true).await;
    let peer_store = chain.store(|_| true).await;
    chain.follower(&peer_store, vec![]).pass().await.unwrap();
    let wrong = vec![(account(1), RewardAmount::from(5u64))];
    let row = peer_store
        .state_row(BlockNumber::new(3))
        .await
        .unwrap()
        .unwrap();
    // A row stored again is kept as it is, so the wrong balances go to a fresh store.
    let liar = memory_store();
    for block in &chain.blocks {
        block.save(&liar, false).await;
    }
    let mut lying_row = row.clone();
    lying_row.rewards_at = BlockNumber::new(3);
    liar.save_state_row(BlockNumber::new(3), &lying_row, Some(&wrong))
        .await
        .unwrap();
    liar.save_chain_config(&row.chain_config).await.unwrap();
    let peer = http_api(&liar).await.parse().unwrap();

    let store = chain.store(|h| h != 3).await;
    assert!(chain.follower(&store, vec![peer]).pass().await.is_err());
    assert_eq!(store.state_row(BlockNumber::new(3)).await.unwrap(), None);
}

/// A store far behind its newest height takes the newest height's state from a peer rather
/// than applying every height before.
#[tokio::test]
async fn jumps_to_the_newest_height_from_a_peer() {
    let n = KEPT_STATES + 5;
    let chain = Chain::new(n, |_| true).await;
    let peer = chain.followed_peer().await;
    // Only genesis has a sent state, so applying would need the peer at every height.
    let store = chain.store(|h| h == 0).await;
    chain.follower(&store, vec![peer]).pass().await.unwrap();
    chain.assert_followed(&store, n - 1).await;
    assert_eq!(store.state_row(BlockNumber::new(1)).await.unwrap(), None);
}

/// Only the holder of the lease follows the state.
#[tokio::test]
async fn follows_only_under_the_lease() {
    let chain = Chain::new(3, |_| true).await;
    let store = chain.store(|_| true).await;
    assert!(
        store
            .lease(super::LEASE, "other", super::LEASE_TTL)
            .await
            .unwrap()
    );
    chain.follower(&store, vec![]).pass().await.unwrap();
    assert_eq!(store.newest_state_row().await.unwrap(), None);
}

/// Catchup serves the state the store keeps over main's v1 paths, by height, and not that of
/// heights it does not keep.
#[tokio::test]
async fn serves_the_v1_catchup_paths() {
    let chain = Chain::new(4, |_| true).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    let url = v1_catchup(&store).await;
    let client = reqwest::Client::new();

    let frontier: serde_json::Value = client
        .get(format!("{url}/v1/catchup/3/99/blocks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected = serde_json::to_value(chain.blocks[3].state.frontier.as_ref().unwrap()).unwrap();
    assert_eq!(frontier, expected);

    let config = chain.blocks[3].state.chain_config;
    let served: ChainConfig = client
        .get(format!("{url}/v1/catchup/chain-config/{}", config.commit()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(served, config);

    let bytes: Vec<u8> = client
        .get(format!("{url}/v1/catchup/reward-merkle-tree-v2/3/0"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut balances: Vec<(RewardAccountV2, RewardAmount)> = bincode::deserialize(&bytes).unwrap();
    balances.sort();
    assert_eq!(balances, chain.balances(3));

    let missing = client
        .get(format!("{url}/v1/catchup/9/0/blocks"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
}

/// Catchup serves the whole fee tree of a height whose fee root is that of the fee balances the
/// store keeps, and nothing of a height whose state it does not keep.
#[tokio::test]
async fn serves_the_v2_fee_tree() {
    let chain = Chain::new(3, |_| true).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    let catchup = Catchup::new(Arc::new(store.clone()), None, 10);
    let request = |height| Request::new(proto::GetCatchupFeeBalancesRequest { height });
    let tree = catchup
        .get_catchup_fee_balances(request(Some(2)))
        .await
        .unwrap()
        .into_inner()
        .tree;
    let tree: FeeMerkleTree = bincode::deserialize(&tree).unwrap();
    let header = chain.blocks[2].item.proposal.block_header();
    assert_eq!(tree.commitment(), header.fee_merkle_tree_root());

    let frontier = Request::new(proto::GetCatchupBlocksFrontierRequest { height: Some(7) });
    let status = catchup
        .get_catchup_blocks_frontier(frontier)
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    let status = catchup
        .get_catchup_fee_balances(request(None))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);

    let unfollowed = chain.store(|_| true).await;
    let catchup = Catchup::new(Arc::new(unfollowed), None, 10);
    let status = catchup
        .get_catchup_fee_balances(request(Some(2)))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound, "no state is kept");
}

/// A chain from genesis in which height `h` credits `account(h)` with `h`, where `rewarded`.
struct Chain {
    blocks: Vec<ChainBlock>,
    fees: Vec<(FeeAccount, FeeAmount)>,
    genesis: GenesisState,
    rewarded: Vec<bool>,
}

#[derive(Clone)]
struct ChainBlock {
    item: Item,
    state: BlockState,
}

impl ChainBlock {
    async fn save(&self, store: &LocalStore, with_state: bool) {
        let parts = Parts {
            state: with_state.then(|| self.state.clone()),
            ..Default::default()
        };
        store.save_block(&self.item, &parts).await.unwrap();
    }
}

impl Chain {
    async fn new(n: u64, rewarded: impl Fn(u64) -> bool) -> Self {
        let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
        let genesis_state = ValidatedState::genesis(&instance).0;
        let fees: Vec<_> = genesis_state
            .fee_merkle_tree
            .iter()
            .map(|(a, b)| (*a, *b))
            .collect();
        let genesis_item = item_at(0).await;
        let chain_config = genesis_item
            .proposal
            .block_header()
            .chain_config()
            .resolve()
            .unwrap();
        let mut blocks_tree = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        let mut balances = Vec::new();
        let mut blocks: Vec<ChainBlock> = Vec::new();
        let mut flags = Vec::new();
        for h in 0..n {
            let mut changes = Vec::new();
            let credit = h > 0 && rewarded(h);
            if credit {
                changes.push((account(h), RewardAmount::from(h)));
                balances.push((account(h), RewardAmount::from(h)));
            }
            flags.push(credit);
            if let Some(parent) = blocks.last() {
                blocks_tree
                    .push(parent.item.proposal.block_header().commit())
                    .unwrap();
            }
            let rewards =
                RewardMerkleTreeV2::from_kv_set(REWARD_MERKLE_TREE_V2_HEIGHT, &balances).unwrap();
            let mut item = item_at(h).await;
            let mut header = item.proposal.block_header().clone();
            *header.block_merkle_tree_root_mut() = blocks_tree.commitment();
            set_reward_root(&mut header, rewards.commitment());
            *item.proposal.block_header_mut() = header;
            item.cert1.data.leaf_commit = item.proposal.commit();
            let frontier = blocks_tree
                .num_leaves()
                .checked_sub(1)
                .map(|last| blocks_tree.lookup(last).expect_ok().unwrap().1);
            blocks.push(ChainBlock {
                item,
                state: BlockState {
                    frontier,
                    chain_config,
                    reward_changes: changes,
                },
            });
        }
        Self {
            blocks,
            genesis: GenesisState {
                fee_balances: fees.clone(),
                chain_config,
            },
            fees,
            rewarded: flags,
        }
    }

    /// A store with the chain, and the sent state of each height `with_state` takes.
    async fn store(&self, with_state: impl Fn(u64) -> bool) -> LocalStore {
        let store = memory_store();
        for (h, block) in self.blocks.iter().enumerate() {
            block.save(&store, with_state(h as u64)).await;
        }
        store
    }

    /// The URL of an API service whose store has followed the whole chain.
    async fn followed_peer(&self) -> Url {
        let store = self.store(|_| true).await;
        self.follower(&store, vec![]).pass().await.unwrap();
        http_api(&store).await.parse().unwrap()
    }

    fn follower(&self, store: &LocalStore, peers: Vec<Url>) -> StateFollower {
        follower(store, peers, self.genesis.clone())
    }

    /// The reward balances after `height`, sorted.
    fn balances(&self, height: u64) -> Vec<(RewardAccountV2, RewardAmount)> {
        let mut balances: Vec<_> = (1..=height)
            .filter(|h| self.rewarded[*h as usize])
            .map(|h| (account(h), RewardAmount::from(h)))
            .collect();
        balances.sort();
        balances
    }

    /// Asserts that `store` keeps the state after `newest` as the newest, as the chain has it.
    async fn assert_followed(&self, store: &LocalStore, newest: u64) {
        let (height, row) = store.newest_state_row().await.unwrap().unwrap();
        assert_eq!(*height, newest);
        let state = &self.blocks[newest as usize].state;
        let rewards_at = (0..=newest)
            .rev()
            .find(|h| *h == 0 || self.rewarded[*h as usize])
            .unwrap();
        assert_eq!(
            row,
            StateRow {
                frontier: state.frontier.clone(),
                chain_config: state.chain_config,
                rewards_at: BlockNumber::new(rewards_at),
            }
        );
        let commitment = state.chain_config.commit();
        assert_eq!(
            store.chain_config(commitment).await.unwrap(),
            Some(state.chain_config)
        );
    }
}

fn follower(store: &LocalStore, peers: Vec<Url>, genesis: GenesisState) -> StateFollower {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let peers = Arc::new(Peers::new(store.clone(), peers, None));
    StateFollower::new(store, peers, genesis, "me".into())
}

/// Serves main's v1 catchup paths over `store`, returning the base URL.
async fn v1_catchup(store: &LocalStore) -> String {
    let catchup = Arc::new(Catchup::new(Arc::new(store.clone()), None, 10));
    let router = espresso_api::router_catchup_v1(catchup);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

fn account(h: u64) -> RewardAccountV2 {
    RewardAccountV2(Address::left_padding_from(&h.to_be_bytes()))
}

/// Sets the v2 reward root of `header`, which has no setter, through its JSON form.
fn set_reward_root(
    header: &mut Header,
    root: <RewardMerkleTreeV2 as MerkleTreeScheme>::Commitment,
) {
    let mut json = serde_json::to_value(&*header).unwrap();
    json["fields"]["reward_merkle_tree_root"] = serde_json::to_value(root).unwrap();
    *header = serde_json::from_value(json).unwrap();
}
