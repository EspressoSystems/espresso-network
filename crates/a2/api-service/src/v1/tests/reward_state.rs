//! The v1 reward-state and reward-state-v2 routes.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy::{
    hex,
    primitives::{Address, B256, U256, address},
    sol_types::SolCall,
};
use axum::{Json, Router, extract::State, routing::post};
use committable::Committable;
use espresso_api::{error::AvailabilityError, v1::RewardApi};
use espresso_types::{
    ChainConfig, NodeState,
    v0::sparse_mt::KeccakNode,
    v0_3::{
        RewardAccountQueryDataV1, RewardAccountV1, RewardAmount, RewardMerkleProofV1,
        RewardMerkleTreeV1,
    },
    v0_4::{
        REWARD_MERKLE_TREE_V2_HEIGHT, RewardAccountQueryDataV2, RewardAccountV2, RewardMerkleTreeV2,
    },
    v0_6::RewardAccountProofV2,
};
use hotshot_contract_adapter::{
    reward::RewardClaimInput,
    sol_types::{LightClientV3, StakeTableV3},
};
use hotshot_types::data::BlockNumber;
use jf_merkle_tree_compat::{MerkleCommitment, MerkleTreeScheme, prelude::Sha3Node};
use serde_json::{Value, json};
use store_api::{RewardWrite, StateRow, Store};
use store_service::LocalStore;
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};
use url::Url;
use versions::{DRB_AND_HEADER_UPGRADE_VERSION, EPOCH_VERSION, NEW_PROTOCOL_VERSION, Version};

use super::{EPOCH_HEIGHT, PREFIXES, V1Client, caught_up, get, serve_with_l1, set_field, status};
use crate::{
    ApiService,
    tests::{item_of_version, memory_store},
    v1::V1,
};

/// The stake table contract the chain config names.
const STAKE_TABLE: Address = address!("0x00000000000000000000000000000000000000a1");

/// The light client contract the fake L1 names.
const LIGHT_CLIENT: Address = address!("0x00000000000000000000000000000000000000b2");

const A: Address = address!("0x000000000000000000000000000000000000000a");
const B: Address = address!("0x000000000000000000000000000000000000000b");
const C: Address = address!("0x000000000000000000000000000000000000000c");

/// An account without a balance.
const D: Address = address!("0x000000000000000000000000000000000000000d");

/// The newest height of the test chain.
const NEWEST: u64 = 25;

/// Proofs, balances and claim inputs come from the tree of the boundary a height resolves to,
/// once the light client contract finalized it, under each mount and prefix. An account without
/// a balance, a zero balance in a claim, a height before the first boundary or after the newest,
/// and a boundary not finalized are 404s; the latest routes answer at the finalized boundary.
#[tokio::test]
async fn serves_the_proofs_of_finalized_boundaries() {
    let store = chain_store().await;
    let l1 = FakeL1::serve(23).await;
    let base = serve_with_l1(&store, Some(l1.url.clone())).await;
    caught_up(&base, NEWEST + 1).await;
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for (height, boundary) in [(20, 20), (25, 20), (10, 10), (19, 10)] {
            let path = format!("reward-state-v2/proof/{height}/{A}");
            let proof: Value = get(&client, &path).await;
            assert_eq!(proof, json!(expected_proof(boundary, A)), "{prefix}{path}");
            for module in ["reward-state", "reward-state-v2"] {
                let path = format!("{module}/reward-balance/{height}/{A}");
                let balance: RewardAmount = get(&client, &path).await;
                assert_eq!(balance, balances(boundary)[0].1, "{prefix}{path}");
            }
        }
        let path = format!("reward-state-v2/reward-claim-input/22/{C}");
        let claim: RewardClaimInput = get(&client, &path).await;
        let expected = expected_proof(20, C).to_reward_claim_input().unwrap();
        assert_eq!(claim, expected, "{prefix}{path}");
        for module in ["reward-state", "reward-state-v2"] {
            let path = format!("{module}/proof/latest/{A}");
            let proof: Value = get(&client, &path).await;
            assert_eq!(proof, json!(expected_proof(20, A)), "{prefix}{path}");
            let path = format!("{module}/reward-balance/latest/{C}");
            let balance: RewardAmount = get(&client, &path).await;
            assert_eq!(balance, RewardAmount(U256::from(5)), "{prefix}{path}");
        }
    }
    for (path, code) in [
        (format!("reward-state-v2/proof/9/{A}"), 404),
        (format!("reward-state-v2/proof/26/{A}"), 404),
        (format!("reward-state-v2/proof/20/{D}"), 404),
        (format!("reward-state-v2/reward-balance/20/{D}"), 404),
        (format!("reward-state-v2/reward-claim-input/20/{B}"), 404),
        (format!("reward-state-v2/proof/latest/{D}"), 404),
        ("reward-state-v2/proof/20/nonsense".to_string(), 400),
    ] {
        assert_eq!(status(&base, &format!("v1/{path}")).await, code, "{path}");
    }
    // The light client contract and its finalized state, once.
    assert_eq!(l1.calls.load(Ordering::SeqCst), 2);

    let l1 = FakeL1::serve(15).await;
    let base = serve_with_l1(&store, Some(l1.url)).await;
    caught_up(&base, NEWEST + 1).await;
    assert_eq!(
        status(&base, &format!("v1/reward-state-v2/proof/20/{A}")).await,
        404
    );
    let client = V1Client::new(base.join("v1/").unwrap());
    let proof: Value = get(&client, &format!("reward-state-v2/proof/12/{A}")).await;
    assert_eq!(proof, json!(expected_proof(10, A)));
    let latest: RewardAmount =
        get(&client, &format!("reward-state/reward-balance/latest/{A}")).await;
    assert_eq!(latest, balances(10)[0].1);

    // No boundary finalized yet.
    let base = serve_with_l1(&store, Some(FakeL1::serve(5).await.url)).await;
    caught_up(&base, NEWEST + 1).await;
    for path in [format!("proof/latest/{A}"), format!("proof/12/{A}")] {
        let path = format!("v1/reward-state-v2/{path}");
        assert_eq!(status(&base, &path).await, 404, "{path}");
    }

    // L1 cannot be read: nothing listens on port 1.
    let base = serve_with_l1(&store, Some("http://127.0.0.1:1".parse().unwrap())).await;
    caught_up(&base, NEWEST + 1).await;
    for (path, code) in [
        (format!("proof/20/{A}"), 500),
        (format!("reward-balance/latest/{A}"), 500),
        ("proof/20/nonsense".to_string(), 400),
        ("reward-merkle-tree-v2/20".to_string(), 200),
    ] {
        let path = format!("v1/reward-state-v2/{path}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }
}

/// Heights from before V0.5 have no proofs, nor heights that resolve to a boundary from before
/// it: rewards accrued per block then, and main's nodes kept proofs of those heights themselves,
/// for a while. The v1 tree of a V0.3 height is served only if it is empty, as main's nodes keep
/// no nodes of it, by the proof route and the catchup paths alike. Balances that do not lead to
/// the header's root are not served.
#[tokio::test]
async fn refuses_what_main_cannot_answer() {
    let v4 = |height| match height <= 10 {
        true => DRB_AND_HEADER_UPGRADE_VERSION,
        false => NEW_PROTOCOL_VERSION,
    };
    let store = chain_with(NEWEST, v4, |boundary| Some(balances(boundary))).await;
    let base = serve_with_l1(&store, Some(FakeL1::serve(23).await.url)).await;
    caught_up(&base, NEWEST + 1).await;
    for (path, code) in [
        (format!("proof/20/{A}"), 200),
        (format!("proof/12/{A}"), 404),
        (format!("proof/10/{A}"), 404),
    ] {
        let path = format!("v1/reward-state-v2/{path}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }
    let base = serve_with_l1(&store, Some(FakeL1::serve(15).await.url)).await;
    caught_up(&base, NEWEST + 1).await;
    let path = format!("v1/reward-state-v2/proof/latest/{A}");
    assert_eq!(status(&base, &path).await, 404, "{path}");

    let v3 = |height| match height <= 12 {
        true => EPOCH_VERSION,
        false => NEW_PROTOCOL_VERSION,
    };
    let store = chain_with(NEWEST, v3, |boundary| Some(balances(boundary))).await;
    let base = serve_with_l1(&store, None).await;
    caught_up(&base, NEWEST + 1).await;
    for (height, code) in [(5, 200), (12, 404), (20, 200)] {
        let path = format!("v1/reward-state/proof/{height}/{A}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }

    let http = reqwest::Client::new();
    for (height, code) in [(5, 200), (12, 404), (20, 200), (NEWEST + 1, 404)] {
        let path = format!("v1/catchup/{height}/0/reward-accounts");
        let accounts = [RewardAccountV1::from(RewardAccountV2(A))];
        let response = http.post(base.join(&path).unwrap()).json(&accounts).send();
        assert_eq!(response.await.unwrap().status(), code, "{path}");
    }
    for (path, code) in [
        (format!("5/0/reward-account/{A}"), 200),
        (format!("12/0/reward-account/{A}"), 404),
        (format!("20/0/reward-account/{A}"), 200),
        ("20/0/reward-account/nonsense".to_string(), 400),
        (format!("{}/0/reward-account/{A}", NEWEST + 1), 404),
    ] {
        let path = format!("v1/catchup/{path}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }
    let client = V1Client::new(base.join("v1/").unwrap());
    let account: RewardAccountQueryDataV1 =
        get(&client, &format!("catchup/20/0/reward-account/{A}")).await;
    assert_eq!(account.balance, U256::ZERO);
    let response = http
        .post(base.join("v1/catchup/20/0/reward-accounts").unwrap())
        .json(&Vec::<RewardAccountV1>::new())
        .send();
    let tree: RewardMerkleTreeV1 = response.await.unwrap().json().await.unwrap();
    assert_eq!(tree.commitment().digest(), Sha3Node::default());

    let tampered = |boundary| match boundary {
        20 => Some(balances(10)),
        boundary => Some(balances(boundary)),
    };
    let store = chain_with(NEWEST, |_| NEW_PROTOCOL_VERSION, tampered).await;
    let base = serve_with_l1(&store, Some(FakeL1::serve(23).await.url)).await;
    caught_up(&base, NEWEST + 1).await;
    for (path, code) in [
        ("reward-merkle-tree-v2/20".to_string(), 404),
        ("reward-merkle-tree-v2/10".to_string(), 200),
        (format!("proof/20/{A}"), 404),
        (format!("proof/12/{A}"), 200),
    ] {
        let path = format!("v1/reward-state-v2/{path}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }
}

/// The trees of epoch boundaries are served whole and in pages, in the tree's order with each
/// page reversed, without an L1 provider, which only the proofs need. Heights between
/// boundaries are not kept.
#[tokio::test]
async fn serves_the_trees_of_boundaries() {
    let store = chain_store().await;
    let base = serve_with_l1(&store, None).await;
    caught_up(&base, NEWEST + 1).await;
    let tree = tree_of(20);
    let ordered: Vec<(RewardAccountV2, RewardAmount)> = tree
        .iter()
        .map(|(account, amount)| (*account, *amount))
        .collect();
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for module in ["reward-state", "reward-state-v2"] {
            let path = format!("{module}/reward-merkle-tree-v2/20");
            let bytes: Vec<u8> = get(&client, &path).await;
            assert_eq!(
                bytes,
                bincode::serialize(&ordered).unwrap(),
                "{prefix}{path}"
            );
            let path = format!("{module}/reward-amounts/20/1/2");
            let page: Vec<(Address, RewardAmount)> = get(&client, &path).await;
            let expected: Vec<_> = ordered[1..3].iter().rev().map(|(a, b)| (a.0, *b)).collect();
            assert_eq!(page, expected, "{prefix}{path}");
            let path = format!("{module}/reward-amounts/20/{}/5", ordered.len());
            let page: Vec<(Address, RewardAmount)> = get(&client, &path).await;
            assert!(page.is_empty(), "{prefix}{path}");
            let path = format!("{module}/block-height");
            assert_eq!(get::<u64>(&client, &path).await, NEWEST, "{prefix}{path}");
            let path = format!("{module}/reward-merkle-tree-v2/0");
            let bytes: Vec<u8> = get(&client, &path).await;
            let none: Vec<(RewardAccountV2, RewardAmount)> = Vec::new();
            assert_eq!(bytes, bincode::serialize(&none).unwrap(), "{prefix}{path}");
            let path = format!("{prefix}{module}/healthcheck");
            assert_eq!(status(&base, &path).await, 200, "{path}");
        }
    }
    for (path, code) in [
        (format!("reward-amounts/20/{}/1", ordered.len() + 1), 404),
        ("reward-amounts/20/0/10001".to_string(), 400),
        ("reward-amounts/21/0/1".to_string(), 404),
        ("reward-merkle-tree-v2/21".to_string(), 404),
        ("reward-merkle-tree-v2/30".to_string(), 404),
        (format!("proof/20/{A}"), 501),
        (format!("reward-balance/latest/{A}"), 501),
        (format!("reward-claim-input/20/{A}"), 501),
        ("proof/20/nonsense".to_string(), 400),
    ] {
        let path = format!("v1/reward-state-v2/{path}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }
}

/// The v1 tree is empty after V3, so every account has a zero balance and a proof of absence
/// at every stored height. Paths are found in no tree but an empty one, whose root is the default
/// digest, as main's nodes keep no paths, by height or by commitment.
#[tokio::test]
async fn answers_the_v1_tree_and_paths_as_main() {
    let store = chain_store().await;
    let base = serve_with_l1(&store, None).await;
    caught_up(&base, NEWEST + 1).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    for height in [0, 20, NEWEST] {
        let path = format!("reward-state/proof/{height}/{A}");
        let proof: RewardAccountQueryDataV1 = get(&client, &path).await;
        assert_eq!(proof.balance, U256::ZERO, "{path}");
        assert!(
            matches!(proof.proof.proof, RewardMerkleProofV1::Absence(_)),
            "{path}"
        );
    }
    let empty = RewardMerkleTreeV2::new(REWARD_MERKLE_TREE_V2_HEIGHT).commitment();
    assert_eq!(empty.digest(), KeccakNode::default());
    for height in [0, 9] {
        let path = format!("reward-state-v2/{height}/{A}");
        let proof: Value = get(&client, &path).await;
        let nodes = proof["proof"].as_array().unwrap();
        assert_eq!(nodes.len(), REWARD_MERKLE_TREE_V2_HEIGHT + 1, "{path}");
        assert!(
            nodes.iter().all(|node| *node == json!("Empty")),
            "{path}: {proof}"
        );
    }
    for (path, code) in [
        (format!("reward-state/proof/{}/{A}", NEWEST + 1), 404),
        ("reward-state/proof/20/nonsense".to_string(), 400),
        (format!("reward-state-v2/20/{A}"), 404),
        (format!("reward-state/20/{A}"), 404),
        (format!("reward-state/5/{A}"), 200),
        (format!("reward-state-v2/{}/{A}", NEWEST + 1), 404),
        (format!("reward-state-v2/commit/{empty}/{A}"), 200),
        (format!("reward-state/commit/{empty}/{A}"), 200),
        (
            format!("reward-state-v2/commit/{}/{A}", tree_of(20).commitment()),
            404,
        ),
        ("reward-state-v2/commit/nonsense/0x0a".to_string(), 400),
        ("reward-state-v2/20/nonsense".to_string(), 400),
    ] {
        assert_eq!(status(&base, &format!("v1/{path}")).await, code, "{path}");
    }
}

/// A store of heights 0 to [`NEWEST`], each with its state: no balances before height 10, those
/// of [`balances`] from each boundary on, and the reward root of them in each header.
async fn chain_store() -> LocalStore {
    chain_with(
        NEWEST,
        |_| NEW_PROTOCOL_VERSION,
        |boundary| Some(balances(boundary)),
    )
    .await
}

/// The chain config of the tests' chains, naming [`STAKE_TABLE`].
fn chain_config() -> ChainConfig {
    ChainConfig {
        stake_table_contract: Some(STAKE_TABLE),
        ..NodeState::mock().chain_config
    }
}

/// A store as [`chain_store`] of heights 0 to `newest`, with headers of `version(height)` and the
/// balances `stored(boundary)` kept after each height, and no state where they are `None`. Its
/// headers still name the roots of [`balances`].
async fn chain_with(
    newest: u64,
    version: impl Fn(u64) -> Version,
    stored: impl Fn(u64) -> Option<Vec<(RewardAccountV2, RewardAmount)>>,
) -> LocalStore {
    let chain_config = chain_config();
    let mut instance = NodeState::mock().with_chain_config(chain_config);
    instance.genesis_header.chain_config = chain_config;
    let store = memory_store();
    for height in 0..=newest {
        let boundary = height - height % EPOCH_HEIGHT;
        let mut item = item_of_version(instance.clone(), height, version(height)).await;
        let header = item.proposal.block_header_mut();
        let mut fields = serde_json::to_value(&*header).unwrap();
        let root = tree_of(boundary).commitment();
        set_field(&mut fields, "reward_merkle_tree_root", json!(root));
        *header = serde_json::from_value(fields).unwrap();
        item.cert1.data.leaf_commit = item.proposal.commit();
        store.save_block(&item, &Default::default()).await.unwrap();
        let row = StateRow {
            frontier: None,
            chain_config,
        };
        let Some(stored) = stored(boundary) else {
            continue;
        };
        let rewards = RewardWrite::All(stored);
        store
            .save_state_row(BlockNumber::new(height), &row, Some(&rewards))
            .await
            .unwrap();
    }
    store
}

/// The balances after the boundary `boundary`: A and B after 10, all four but D after 20, B's
/// being zero then.
fn balances(boundary: u64) -> Vec<(RewardAccountV2, RewardAmount)> {
    let amount = |n: u64| RewardAmount(U256::from(n));
    match boundary {
        0 => vec![],
        10 => vec![(A.into(), amount(1)), (B.into(), amount(2))],
        _ => vec![
            (A.into(), amount(3)),
            (B.into(), amount(0)),
            (C.into(), amount(5)),
        ],
    }
}

fn tree_of(boundary: u64) -> RewardMerkleTreeV2 {
    RewardMerkleTreeV2::from_kv_set(REWARD_MERKLE_TREE_V2_HEIGHT, balances(boundary)).unwrap()
}

/// The proof of `account` that main's nodes keep at `boundary`.
fn expected_proof(boundary: u64, account: Address) -> RewardAccountQueryDataV2 {
    let (proof, balance) = RewardAccountProofV2::prove(&tree_of(boundary), account).unwrap();
    RewardAccountQueryDataV2 { balance, proof }
}

/// An L1 provider that answers the two calls the reward routes make: the stake table contract's
/// `lightClient()`, with [`LIGHT_CLIENT`], and its `finalizedState()`, with a fixed height.
struct FakeL1 {
    url: Url,

    /// How many calls it answered.
    calls: Arc<AtomicUsize>,
}

impl FakeL1 {
    async fn serve(finalized: u64) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/", post(answer))
            .with_state((calls.clone(), finalized));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url: url.parse().unwrap(),
            calls,
        }
    }
}

/// The answer to the JSON-RPC `request`.
async fn answer(
    State((calls, finalized)): State<(Arc<AtomicUsize>, u64)>,
    Json(request): Json<Value>,
) -> Json<Value> {
    assert_eq!(request["method"], "eth_call", "{request}");
    calls.fetch_add(1, Ordering::SeqCst);
    let call = &request["params"][0];
    let to: Address = serde_json::from_value(call["to"].clone()).unwrap();
    let input = call["input"].as_str().or(call["data"].as_str()).unwrap();
    let input = hex::decode(input).unwrap();
    let result = if input == StakeTableV3::lightClientCall::SELECTOR {
        assert_eq!(to, STAKE_TABLE);
        B256::left_padding_from(LIGHT_CLIENT.as_slice()).to_vec()
    } else if input == LightClientV3::finalizedStateCall::SELECTOR {
        assert_eq!(to, LIGHT_CLIENT);
        [U256::from(7), U256::from(finalized), U256::ZERO]
            .iter()
            .flat_map(|word| word.to_be_bytes::<32>())
            .collect()
    } else {
        panic!("unexpected call {call}");
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": hex::encode_prefixed(result)}))
}

/// Pruned heights are not answered, even while the tree after them is cached.
#[tokio::test]
async fn refuses_pruned_heights() {
    let store = chain_store().await;
    let base = serve_with_l1(&store, Some(FakeL1::serve(23).await.url)).await;
    caught_up(&base, NEWEST + 1).await;
    for path in [
        format!("proof/12/{A}"),
        "reward-merkle-tree-v2/10".to_string(),
    ] {
        let path = format!("v1/reward-state-v2/{path}");
        assert_eq!(status(&base, &path).await, 200, "{path}");
    }

    store.prune(Duration::ZERO, 6).await.unwrap();
    timeout(Duration::from_secs(10), async {
        while status(&base, "v1/reward-state-v2/reward-merkle-tree-v2/10").await != 404 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for (path, code) in [
        (format!("reward-state-v2/proof/12/{A}"), 404),
        ("reward-state-v2/reward-amounts/10/0".to_string(), 404),
        (format!("reward-state-v2/9/{A}"), 404),
        (format!("reward-state-v2/proof/20/{A}"), 200),
    ] {
        let path = format!("v1/{path}");
        assert_eq!(status(&base, &path).await, code, "{path}");
    }
}

/// While the store's state is behind the finalized boundary, the latest proofs are those of the
/// newest boundary it keeps the state after, and the finalized boundary is not answered until the
/// store keeps the state after it.
#[tokio::test]
async fn serves_the_latest_proofs_the_store_keeps() {
    let lagging = |boundary| (boundary < 20).then(|| balances(boundary));
    let store = chain_with(NEWEST, |_| NEW_PROTOCOL_VERSION, lagging).await;
    let base = serve_with_l1(&store, Some(FakeL1::serve(23).await.url)).await;
    caught_up(&base, NEWEST + 1).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let latest: RewardAmount = get(
        &client,
        &format!("reward-state-v2/reward-balance/latest/{A}"),
    )
    .await;
    assert_eq!(latest, balances(10)[0].1);
    let path = format!("v1/reward-state-v2/proof/20/{A}");
    assert_eq!(status(&base, &path).await, 404, "{path}");

    let row = StateRow {
        frontier: None,
        chain_config: chain_config(),
    };
    let rewards = RewardWrite::All(balances(20));
    store
        .save_state_row(BlockNumber::new(20), &row, Some(&rewards))
        .await
        .unwrap();
    assert_eq!(status(&base, &path).await, 200, "{path}");
    let latest: RewardAmount = get(
        &client,
        &format!("reward-state-v2/reward-balance/latest/{A}"),
    )
    .await;
    assert_eq!(latest, balances(20)[0].1);
}

/// Requests for more boundaries than may wait for a rebuild are refused with 503 at once, and
/// requests for a boundary that waits join its rebuild. A boundary whose balances do not lead to
/// its root is not rebuilt again.
#[tokio::test]
async fn limits_the_rebuilds_waiting() {
    let store = chain_with(
        45,
        |_| NEW_PROTOCOL_VERSION,
        |boundary| Some(balances(boundary)),
    );
    let store: Arc<dyn Store> = Arc::new(store.await);
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let v1 = V1(Arc::new(
        ApiService::new(store, &consensus, EPOCH_HEIGHT).unwrap(),
    ));
    let trees = &v1.0.reward_trees;
    let building = trees.builds.acquire().await.unwrap();
    let waiting: Vec<_> = [0, 10, 20, 30, 10]
        .into_iter()
        .map(|height| {
            let v1 = V1(v1.0.clone());
            tokio::spawn(async move { v1.get_reward_merkle_tree_v2(height).await })
        })
        .collect();
    timeout(Duration::from_secs(10), async {
        while trees.queue.available_permits() > 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let err = v1.get_reward_merkle_tree_v2(40).await.unwrap_err();
    assert!(
        matches!(err.downcast_ref(), Some(AvailabilityError::Unavailable(_))),
        "{err:#}"
    );
    assert!(waiting.iter().all(|task| !task.is_finished()));

    drop(building);
    let mut answers = Vec::new();
    for task in waiting {
        answers.push(task.await.unwrap().is_ok());
    }
    assert_eq!(answers, [true; 5]);
    assert_eq!(trees.queue.available_permits(), 4);
}

/// A boundary whose kept balances do not lead to its root is not rebuilt again: it is refused
/// while no rebuild may start.
#[tokio::test]
async fn does_not_rebuild_unprovable_trees() {
    let tampered = |boundary| match boundary {
        20 => Some(balances(10)),
        boundary => Some(balances(boundary)),
    };
    let store: Arc<dyn Store> =
        Arc::new(chain_with(NEWEST, |_| NEW_PROTOCOL_VERSION, tampered).await);
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let v1 = V1(Arc::new(
        ApiService::new(store, &consensus, EPOCH_HEIGHT).unwrap(),
    ));
    assert!(v1.get_reward_merkle_tree_v2(20).await.is_err());
    let trees = &v1.0.reward_trees;
    assert!(trees.unprovable.lock().unwrap().contains(&20));
    let _building = trees.builds.acquire().await.unwrap();
    let answer = timeout(Duration::from_secs(1), v1.get_reward_merkle_tree_v2(20)).await;
    assert!(answer.unwrap().is_err());
}
