//! The v1 token routes.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use alloy::{
    hex,
    primitives::{Address, B256, U256, address, utils::format_ether},
};
use axum::{Json, Router, extract::State, routing::post};
use committable::Committable;
use espresso_types::{
    ChainConfig, ChainId, DECAF_CHAIN_ID, MAINNET_CHAIN_ID, NodeState, known_initial_supply,
    unlock_schedule::unlocked_amount_at, v0_3::RewardAmount,
};
use serde_json::{Value, json};
use store_api::{Parts, Store};
use store_service::LocalStore;
use tokio::net::TcpListener;
use url::Url;

use super::{EPOCH_HEIGHT, PREFIXES, V1Client, caught_up, client_of, get, network_config, status};
use crate::{
    ApiService, Compat,
    tests::{item_on, memory_store},
};

/// The stake table contract main's nodes know the token's initial supply on mainnet for.
const MAINNET_STAKE_TABLE: Address = address!("0xcef474d372b5b09defe2af187bf17338dc704451");

/// The stake table contract main's nodes know the token's initial supply on decaf for.
const DECAF_STAKE_TABLE: Address = address!("0x40304fbe94d5e7d1492dd90c53a2d63e8506a037");

/// The token contract the fake L1 names.
const TOKEN: Address = address!("0x00000000000000000000000000000000000000e5");

/// A stake table contract on a network main's nodes do not know the initial supply for.
const OTHER_STAKE_TABLE: Address = address!("0x0000000000000000000000000000000000000001");

/// A time after the token's generation event, while part of it is still locked: 2027-01-15.
const NOW: u64 = 1_800_000_000;

/// The figures follow main's formulas from the newest header's time and distributed rewards,
/// the initial supply known for the network and the token's supply on L1, which is read through
/// the L1 provider once per hour. Mainnet locks what the schedule has not released; decaf locks
/// nothing.
#[tokio::test]
async fn serves_the_token_supply() {
    let reward = U256::from(7_000_000_000_000_000_000u128);
    for (chain_id, contract) in [
        (MAINNET_CHAIN_ID, MAINNET_STAKE_TABLE),
        (DECAF_CHAIN_ID, DECAF_STAKE_TABLE),
    ] {
        let initial = known_initial_supply(chain_id, contract).unwrap();
        let on_l1 = initial + U256::from(5_000_000_000_000_000_000u128);
        let l1 = FakeL1::serve(on_l1).await;
        let store = chain_store(chain_id, Some(contract), reward).await;
        let base = serve(&store, Some(l1.url.clone())).await;
        caught_up(&base, 1).await;
        let locked = match chain_id == MAINNET_CHAIN_ID {
            true => initial - unlocked_amount_at(NOW),
            false => U256::ZERO,
        };
        let expected = [
            ("total-minted-supply", on_l1),
            ("circulating-supply", initial + reward - locked),
            ("circulating-supply-ethereum", on_l1 - locked),
            ("total-issued-supply", initial + reward),
            ("total-reward-distributed", reward),
        ];
        for prefix in PREFIXES {
            let client = V1Client::new(base.join(prefix).unwrap());
            for (route, value) in expected {
                let read: String = get(&client, &format!("token/{route}")).await;
                assert_eq!(
                    read,
                    format_ether(value),
                    "{chain_id} {prefix}token/{route}"
                );
            }
        }
        // The token contract and its supply, once.
        assert_eq!(l1.calls.load(Ordering::SeqCst), 2, "{chain_id}");
    }
}

/// Without an L1 provider the routes that need the token's supply on L1 are 501, and the others
/// are served. Elsewhere than mainnet and decaf the initial supply is not known, so only the
/// supply on L1 and the rewards distributed are served. Without a stake table contract nothing is known, and before any block
/// it is not known which network this is.
#[tokio::test]
async fn answers_what_it_cannot_know() {
    let reward = U256::from(1);
    let store = chain_store(MAINNET_CHAIN_ID, Some(MAINNET_STAKE_TABLE), reward).await;
    let base = serve(&store, None).await;
    caught_up(&base, 1).await;
    for (route, code) in [
        ("total-minted-supply", 501),
        ("circulating-supply", 200),
        ("circulating-supply-ethereum", 501),
        ("total-issued-supply", 200),
        ("total-reward-distributed", 200),
    ] {
        assert_eq!(
            status(&base, &format!("v1/token/{route}")).await,
            code,
            "{route}"
        );
    }

    let l1 = FakeL1::serve(U256::from(10)).await;
    let store = chain_store(ChainId::from(35353u64), Some(OTHER_STAKE_TABLE), reward).await;
    let base = serve(&store, Some(l1.url)).await;
    caught_up(&base, 1).await;
    for (route, code) in [
        ("total-minted-supply", 200),
        ("circulating-supply", 501),
        ("circulating-supply-ethereum", 501),
        ("total-issued-supply", 501),
        ("total-reward-distributed", 200),
    ] {
        assert_eq!(
            status(&base, &format!("v1/token/{route}")).await,
            code,
            "{route}"
        );
    }

    let store = chain_store(MAINNET_CHAIN_ID, None, reward).await;
    let base = serve(&store, None).await;
    caught_up(&base, 1).await;
    assert_eq!(status(&base, "v1/token/total-issued-supply").await, 500);

    let base = serve(&memory_store(), None).await;
    assert_eq!(status(&base, "v1/token/total-issued-supply").await, 404);
}

/// A failed read of L1 is a 500 and is not kept: the next request reads it again. The first
/// request fails reading the token contract, the second reading the supply, and the third reads
/// the supply only, the token contract being kept.
#[tokio::test]
async fn reads_l1_again_after_a_failure() {
    let initial = known_initial_supply(MAINNET_CHAIN_ID, MAINNET_STAKE_TABLE).unwrap();
    let l1 = FakeL1::failing(initial, &[0, 2]).await;
    let store = chain_store(MAINNET_CHAIN_ID, Some(MAINNET_STAKE_TABLE), U256::ZERO).await;
    let base = serve(&store, Some(l1.url.clone())).await;
    caught_up(&base, 1).await;
    for _ in 0..2 {
        assert_eq!(status(&base, "v1/token/total-minted-supply").await, 500);
    }
    let read: String = get(&client_of(&base), "token/total-minted-supply").await;
    assert_eq!(read, format_ether(initial));
    assert_eq!(l1.calls.load(Ordering::SeqCst), 4);
}

/// A store with one block, of a chain with `chain_id` and the stake table contract `contract`,
/// at [`NOW`], having distributed `reward`.
async fn chain_store(chain_id: ChainId, contract: Option<Address>, reward: U256) -> LocalStore {
    let chain_config = ChainConfig {
        chain_id,
        stake_table_contract: contract,
        ..NodeState::mock().chain_config
    };
    let mut instance = NodeState::mock().with_chain_config(chain_config);
    instance.genesis_header.chain_config = chain_config;
    let mut item = item_on(instance, 0).await;
    let header = item.proposal.block_header_mut();
    header.set_timestamp(NOW, NOW * 1000);
    let mut fields = serde_json::to_value(&*header).unwrap();
    set_field(
        &mut fields,
        "total_reward_distributed",
        json!(RewardAmount(reward)),
    );
    *header = serde_json::from_value(fields).unwrap();
    item.cert1.data.leaf_commit = item.proposal.commit();
    let store = memory_store();
    store.save_block(&item, &Parts::default()).await.unwrap();
    store
}

/// Sets every field `name` in `value` to `to`.
fn set_field(value: &mut Value, name: &str, to: Value) {
    match value {
        Value::Object(fields) => {
            for (key, field) in fields.iter_mut() {
                match key == name {
                    true => *field = to.clone(),
                    false => set_field(field, name, to.clone()),
                }
            }
        },
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| set_field(item, name, to.clone())),
        _ => {},
    }
}

/// Serves the v1 API over `store`, reading L1 through `l1`.
async fn serve(store: &LocalStore, l1: Option<Url>) -> Url {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let mut service = ApiService::new(store.clone(), &consensus, EPOCH_HEIGHT)
        .unwrap()
        .with_compat(Compat::new(store.clone(), network_config()))
        .with_v1();
    if let Some(l1) = l1 {
        service = service.with_l1_provider(l1);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base: Url = format!("http://{}/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    tokio::spawn(service.serve(listener));
    base
}

/// An L1 provider that answers the two calls the token routes make: the stake table contract's
/// `token()`, with [`TOKEN`], and the token's `totalSupply()`. It fails the calls whose
/// positions, from 0, are in `failing`.
struct FakeL1 {
    url: Url,

    /// How many calls it answered.
    calls: Arc<AtomicUsize>,
}

impl FakeL1 {
    async fn serve(supply: U256) -> Self {
        Self::failing(supply, &[]).await
    }

    async fn failing(supply: U256, failing: &'static [usize]) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let app =
            Router::new()
                .route("/", post(answer))
                .with_state((calls.clone(), supply, failing));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url: url.parse().unwrap(),
            calls,
        }
    }
}

/// The answer to the JSON-RPC `request`: an error for the calls in `failing`.
async fn answer(
    State((calls, supply, failing)): State<(Arc<AtomicUsize>, U256, &'static [usize])>,
    Json(request): Json<Value>,
) -> Json<Value> {
    assert_eq!(request["method"], "eth_call", "{request}");
    if failing.contains(&calls.fetch_add(1, Ordering::SeqCst)) {
        let error = json!({"code": -32000, "message": "unavailable"});
        return Json(json!({"jsonrpc": "2.0", "id": request["id"], "error": error}));
    }
    let call = &request["params"][0];
    let to: Address = serde_json::from_value(call["to"].clone()).unwrap();
    let input = call["input"].as_str().or(call["data"].as_str()).unwrap();
    let word = match input {
        // totalSupply()
        "0x18160ddd" => {
            assert_eq!(to, TOKEN);
            B256::from(supply)
        },
        // token()
        "0xfc0c546a" => {
            assert!([MAINNET_STAKE_TABLE, DECAF_STAKE_TABLE, OTHER_STAKE_TABLE].contains(&to));
            B256::left_padding_from(TOKEN.as_slice())
        },
        _ => panic!("unexpected call {call}"),
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": hex::encode_prefixed(word)}))
}
