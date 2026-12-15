use std::{sync::Arc, time::Duration};

use alloy::primitives::Address;
use committable::Committable;
use espresso_api::proto::{self, catchup_service_server::CatchupService};
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, ChainConfig, FeeAccount, FeeAmount, FeeMerkleTree,
    Header, NodeState, ValidatedState,
    v0_3::RewardAmount,
    v0_4::{REWARD_MERKLE_TREE_V2_HEIGHT, RewardAccountV2, RewardMerkleTreeV2},
};
use hotshot_types::{
    data::BlockNumber, network::NetworkConfig, traits::states::ValidatedState as _,
};
use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
use store_api::{BlockState, Item, Parts, RewardWrite, StateRow, Store};
use store_service::LocalStore;
use tokio::net::TcpListener;
use tonic::{Code, Request};
use url::Url;
use versions::NEW_PROTOCOL_VERSION;

use super::{GenesisState, StateFollower};
use crate::{
    ApiService, Compat,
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
    assert_eq!(rewards_after(&store, 4).await.0, chain.balances(4));
}

/// The follower stores the balances a height changed, and every balance once the changes since
/// it last did add up to as many balances as there are; a height that changes none stores none.
#[tokio::test]
async fn stores_reward_changes_and_copies_of_every_balance() {
    let credited = [None, Some(1), Some(2), Some(1), None, Some(1), Some(2)];
    let chain = Chain::crediting(&credited).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    chain.assert_followed(&store, 6).await;
    // After height 1 there is one balance, after height 2 there are two.
    let changes = [0, 0, 1, 0, 0, 1, 0];
    for (h, changes) in changes.into_iter().enumerate() {
        let h = h as u64;
        assert_eq!(
            rewards_after(&store, h).await,
            (chain.balances(h), changes),
            "{h}"
        );
    }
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

/// A height without a sent state takes the state from a peer's catchup service, and stores only
/// the reward balances that differ from those of the height before.
#[tokio::test]
async fn takes_a_missing_state_from_a_peer() {
    let chain = Chain::new(5, |_| true).await;
    let peer = chain.followed_peer().await;
    let store = chain.store(|h| h != 3).await;
    chain.follower(&store, vec![peer]).pass().await.unwrap();
    chain.assert_followed(&store, 4).await;
    assert_eq!(rewards_after(&store, 3).await, (chain.balances(3), 2));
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
    liar.save_state_row(BlockNumber::new(3), &row, Some(&RewardWrite::All(wrong)))
        .await
        .unwrap();
    liar.save_chain_config(&row.chain_config).await.unwrap();
    let peer = http_api(&liar).await.parse().unwrap();

    let store = chain.store(|h| h != 3).await;
    assert!(chain.follower(&store, vec![peer]).pass().await.is_err());
    assert_eq!(store.state_row(BlockNumber::new(3)).await.unwrap(), None);
}

/// A follower far behind follows every height, so the store keeps the state after each.
#[tokio::test]
async fn follows_every_height_however_far_behind() {
    let chain = Chain::new(12, |_| true).await;
    let peer = chain.followed_peer().await;
    // Only genesis has a sent state, so every later height comes from the peer.
    let store = chain.store(|h| h == 0).await;
    chain.follower(&store, vec![peer]).pass().await.unwrap();
    chain.assert_followed(&store, 11).await;
    for h in 0..12 {
        assert!(
            store
                .state_row(BlockNumber::new(h))
                .await
                .unwrap()
                .is_some()
        );
    }
}

/// A store that pruned the heights after the state it followed starts again from a peer's state
/// at its newest height, and has no state of the heights before.
#[tokio::test]
async fn starts_again_from_a_peer_past_pruned_heights() {
    let chain = Chain::new(10, |_| true).await;
    let peer = chain.followed_peer().await;
    let store = memory_store();
    for block in &chain.blocks[..3] {
        block.save(&store, true).await;
    }
    chain.follower(&store, vec![]).pass().await.unwrap();
    for block in &chain.blocks[3..] {
        block.save(&store, false).await;
    }
    store.prune(Duration::from_secs(60), 2).await.unwrap();
    assert_eq!(*store.bounds().await.unwrap().floor, 8);

    chain.follower(&store, vec![peer]).pass().await.unwrap();
    chain.assert_followed(&store, 9).await;
    assert_eq!(store.state_row(BlockNumber::new(8)).await.unwrap(), None);
}

/// A height whose state no one has stops the follower until enough passes failed at it; then it
/// skips to the first later height a peer has the state after, one height per pass, and goes on
/// from there with the states consensus sent.
#[tokio::test]
async fn skips_the_heights_whose_state_no_one_has() {
    let chain = Chain::new(7, |_| true).await;
    // The peer has the state after every height but 3 and 4, where its reward balances are wrong.
    let liar = memory_store();
    for block in &chain.blocks {
        block.save(&liar, false).await;
    }
    liar.save_fee_balances(&chain.fees).await.unwrap();
    for (h, block) in chain.blocks.iter().enumerate() {
        let h = h as u64;
        let row = StateRow {
            frontier: block.state.frontier.clone(),
            chain_config: block.state.chain_config,
        };
        let balances = chain.balances(if (3..=4).contains(&h) { 2 } else { h });
        liar.save_state_row(BlockNumber::new(h), &row, Some(&RewardWrite::All(balances)))
            .await
            .unwrap();
    }
    let peer = http_api(&liar).await.parse().unwrap();

    let store = chain.store(|h| !(3..=4).contains(&h)).await;
    let mut follower = chain.follower(&store, vec![peer]);
    for _ in 1..super::SKIP_AFTER_FAILURES {
        assert!(follower.pass().await.is_err());
    }
    follower.pass().await.unwrap();
    chain.assert_followed(&store, 2).await;
    // The peer lacks 4 too, so the next pass skips no further.
    follower.pass().await.unwrap();
    chain.assert_followed(&store, 2).await;
    follower.pass().await.unwrap();
    chain.assert_followed(&store, 6).await;
    for h in [3, 4] {
        assert_eq!(store.state_row(BlockNumber::new(h)).await.unwrap(), None);
    }
    assert_eq!(rewards_after(&store, 5).await, (chain.balances(5), 0));
    assert_eq!(rewards_after(&store, 6).await, (chain.balances(6), 1));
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

/// Without `with_main_nodes` the API serves none of main's v1 catchup paths, though it serves
/// the other v1 paths, of a [`Compat`]. The store has the state asked for, so not found is the
/// missing path.
#[tokio::test]
async fn serves_no_v1_catchup_paths_unless_asked() {
    let chain = Chain::new(4, |_| true).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    let url = v1_catchup(&store, false).await;
    let config = chain.blocks[3].state.chain_config;
    let status = reqwest::get(format!("{url}/v1/catchup/chain-config/{}", config.commit()))
        .await
        .unwrap()
        .status();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    let status = reqwest::get(format!("{url}/v1/catchup/3/0/blocks"))
        .await
        .unwrap()
        .status();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
}

/// Catchup serves the state the store keeps over main's v1 paths, by height, and not that of
/// heights it does not keep.
#[tokio::test]
async fn serves_the_v1_catchup_paths() {
    let chain = Chain::new(4, |_| true).await;
    let store = chain.store(|_| true).await;
    chain.follower(&store, vec![]).pass().await.unwrap();
    let url = v1_catchup(&store, true).await;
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

/// A chain from genesis in which height `h` sets the balance of the account it credits to `h`.
struct Chain {
    blocks: Vec<ChainBlock>,
    fees: Vec<(FeeAccount, FeeAmount)>,
    genesis: GenesisState,

    /// The account each height credits, if any.
    credited: Vec<Option<u64>>,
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
    /// A chain of `n` heights, in which height `h` credits `account(h)` where `rewarded`.
    async fn new(n: u64, rewarded: impl Fn(u64) -> bool) -> Self {
        let credited: Vec<_> = (0..n)
            .map(|h| (h > 0 && rewarded(h)).then_some(h))
            .collect();
        Self::crediting(&credited).await
    }

    /// A chain in which height `h` credits `account(credited[h])`, if any.
    async fn crediting(credited: &[Option<u64>]) -> Self {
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
        let mut balances = std::collections::BTreeMap::new();
        let mut blocks: Vec<ChainBlock> = Vec::new();
        for (h, credit) in credited.iter().enumerate() {
            let h = h as u64;
            let mut changes = Vec::new();
            if let Some(credit) = credit {
                changes.push((account(*credit), RewardAmount::from(h)));
                balances.insert(account(*credit), RewardAmount::from(h));
            }
            let balances: Vec<_> = balances.iter().map(|(a, b)| (*a, *b)).collect();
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
            credited: credited.to_vec(),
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

    /// The reward balances after `height`, in account order.
    fn balances(&self, height: u64) -> Vec<(RewardAccountV2, RewardAmount)> {
        let mut balances = std::collections::BTreeMap::new();
        for (h, credit) in self.credited[..=height as usize].iter().enumerate() {
            if let Some(credit) = credit {
                balances.insert(account(*credit), RewardAmount::from(h as u64));
            }
        }
        balances.into_iter().collect()
    }

    /// Asserts that `store` keeps the state after `newest` as the newest, as the chain has it.
    async fn assert_followed(&self, store: &LocalStore, newest: u64) {
        let (height, row) = store.newest_state_row().await.unwrap().unwrap();
        assert_eq!(*height, newest);
        let state = &self.blocks[newest as usize].state;
        assert_eq!(
            row,
            StateRow {
                frontier: state.frontier.clone(),
                chain_config: state.chain_config,
            }
        );
        let commitment = state.chain_config.commit();
        assert_eq!(
            store.chain_config(commitment).await.unwrap(),
            Some(state.chain_config)
        );
    }
}

/// The reward balances `store` keeps after `height`, with how many changes it applied.
async fn rewards_after(
    store: &LocalStore,
    height: u64,
) -> (Vec<(RewardAccountV2, RewardAmount)>, u64) {
    let stored = store
        .reward_balances(BlockNumber::new(height))
        .await
        .unwrap();
    let stored = stored.expect("reward balances");
    (stored.balances, stored.changes)
}

fn follower(store: &LocalStore, peers: Vec<Url>, genesis: GenesisState) -> StateFollower {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let peers = Arc::new(Peers::new(store.clone(), peers, None));
    StateFollower::new(store, peers, genesis, "me".into())
}

/// Serves the API with the v1 paths of a [`Compat`] over `store`, and what main's nodes ask if
/// `main_nodes`, returning the base URL.
async fn v1_catchup(store: &LocalStore, main_nodes: bool) -> String {
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let mut api = ApiService::new(store.clone(), &consensus, 10)
        .unwrap()
        .with_compat(Compat::new(store, NetworkConfig::default()));
    if main_nodes {
        api = api.with_main_nodes();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(api.serve(listener));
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
