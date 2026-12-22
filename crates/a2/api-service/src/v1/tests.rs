use std::{ops::Range, sync::Arc, time::Duration};

use alloy::primitives::{Address, U256, address};
use committable::{Commitment, Committable};
use consensus_api::{
    TransactionsServer,
    proto::{
        SubmitTransactionRequest, SubmitTransactionResponse,
        submit_transaction_request::Transaction as Sent, transactions_server::Transactions,
    },
};
use espresso_api::v1::node::StakeTableWithEpochNumber;
use espresso_contract_deployer::network_config::{
    fetch_epoch_config_from_sequencer, fetch_stake_table_from_sequencer,
};
use espresso_types::{
    AuthenticatedValidatorMap, ChainConfig, ChainId, DECAF_CHAIN_ID, MAINNET_CHAIN_ID, NamespaceId,
    NamespaceProofQueryData, NodeState, PubKey, SeqTypes, StateCertQueryDataV1,
    StateCertQueryDataV2, Transaction,
    v0_3::{AuthenticatedValidator, RegisteredValidator, RewardAmount},
};
use futures::{StreamExt, TryStreamExt};
use hotshot_query_service_types::{
    Header, HeightIndexed,
    availability::{
        BlockQueryData, BlockSummaryQueryData, LeafQueryData, Limits, PayloadQueryData,
        TransactionQueryData, TransactionWithProofQueryData, VidCommonQueryData,
    },
    node::{self, SyncStatusQueryData, TimeWindowQueryData},
};
use hotshot_types::{
    PeerConfig, VersionedDaCommittee,
    data::{BlockNumber, EpochNumber},
    light_client::{StateKeyPair, StateVerKey},
    network::NetworkConfig,
    signature_key::BLSPubKey,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
    traits::signature_key::{SchemeId, SignatureKey},
    utils::root_block_in_epoch,
};
use http_client::{
    Client,
    error::{ClientErr, ClientError},
};
use serde_json::Value;
use store_api::{EpochMembership, Parts, Store};
use store_service::LocalStore;
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};
use tonic::transport::{Server, server::TcpIncoming};
use url::Url;
use vbs::version::{StaticVersion, Version};

use crate::{
    ApiService, Compat,
    repair::tests::cert2,
    tests::{Block, item_at, item_on, memory_store},
};

mod block_state;
mod database;
mod explorer;
mod fee_state;
mod light_client;
mod reward_state;
mod token;

const EPOCH_HEIGHT: u64 = 10;

/// The URL paths main's API may be given as.
const PREFIXES: [&str; 3] = ["", "v0/", "v1/"];

type V1Client = Client<ClientErr, StaticVersion<0, 1>>;

/// Leaves, headers, VID common data and block summaries read back as main's API answers them,
/// singly by each name and in ranges, under each prefix, with the module's healthcheck.
#[tokio::test]
async fn serves_leaves_headers_and_vid_common_under_every_prefix() {
    let store = memory_store();
    let blocks = save_blocks(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for block in &blocks {
            let item = &block.item;
            let header = item.proposal.block_header();
            let height = header.height();
            let leaf = LeafQueryData::new(item.proposal.clone(), item.cert1.clone()).unwrap();
            let read =
                get::<LeafQueryData<SeqTypes>>(&client, &format!("availability/leaf/{height}"))
                    .await;
            assert_eq!(read, leaf, "{prefix}");
            let read = get(&client, &format!("availability/leaf/hash/{}", leaf.hash())).await;
            assert_eq!(leaf, read, "{prefix}");

            let names = [
                height.to_string(),
                format!("hash/{}", header.commit()),
                format!("payload-hash/{}", header.payload_commitment()),
            ];
            let common = VidCommonQueryData::<SeqTypes>::new(header.clone(), block.common.clone());
            for name in names {
                let read =
                    get::<Header<SeqTypes>>(&client, &format!("availability/header/{name}")).await;
                assert_eq!(&read, header, "{prefix}{name}");
                let read = get(&client, &format!("availability/vid/common/{name}")).await;
                assert_eq!(common, read, "{prefix}{name}");
            }

            let summary: BlockSummaryQueryData<SeqTypes> =
                get(&client, &format!("availability/block/summary/{height}")).await;
            let whole = BlockQueryData::new(header.clone(), block.payload.clone());
            assert_eq!(summary, BlockSummaryQueryData::from(whole), "{prefix}");
        }
        let leaves: Vec<LeafQueryData<SeqTypes>> = get(&client, "availability/leaf/0/3").await;
        let headers: Vec<Header<SeqTypes>> = get(&client, "availability/header/1/3").await;
        let commons: Vec<VidCommonQueryData<SeqTypes>> =
            get(&client, "availability/vid/common/0/2").await;
        let summaries: Vec<BlockSummaryQueryData<SeqTypes>> =
            get(&client, "availability/block/summaries/0/3").await;
        let heights: Vec<_> = leaves.iter().map(|leaf| leaf.height()).collect();
        assert_eq!(heights, [0, 1, 2], "{prefix}");
        let heights: Vec<_> = headers.iter().map(|header| header.height()).collect();
        assert_eq!(heights, [1, 2], "{prefix}");
        let heights: Vec<_> = commons.iter().map(|common| common.height()).collect();
        assert_eq!(heights, [0, 1], "{prefix}");
        assert_eq!(summaries.len(), 3, "{prefix}");
        let limits: Limits = get(&client, "availability/limits").await;
        assert_eq!(
            (
                limits.small_object_range_limit,
                limits.large_object_range_limit
            ),
            (500, 100)
        );
        let healthcheck = base
            .join(&format!("{prefix}availability/healthcheck"))
            .unwrap();
        assert!(
            reqwest::get(healthcheck)
                .await
                .unwrap()
                .status()
                .is_success(),
            "{prefix}"
        );
    }
    let missing = reqwest::get(base.join("v1/availability/leaf/3").unwrap()).await;
    assert_eq!(missing.unwrap().status(), 404);
}

/// Ranges are refused as main's API refuses them: over the limit of their kind, and for the ranges
/// requests, empty, inverted, unsorted or overlapping.
#[tokio::test]
async fn refuses_ranges_as_main_does() {
    let store = memory_store();
    save_blocks(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    for path in [
        "header/0/101",
        "leaf/0/501",
        "vid/common/0/501",
        "block/summaries/0/101",
        "block/0/101",
        "payload/0/101",
    ] {
        let url = base.join(&format!("v1/availability/{path}")).unwrap();
        let status = reqwest::get(url).await.unwrap().status();
        assert_eq!(status, 400, "{path}");
    }

    let client = V1Client::new(base.join("v1/").unwrap());
    let client = &client;
    let ranges = |ranges: Vec<Range<u64>>| async move {
        client
            .post::<Vec<LeafQueryData<SeqTypes>>>("availability/leaf/ranges")
            .body_json(&ranges)
            .unwrap()
            .send()
            .await
    };
    let leaves = ranges(vec![0..1, 2..3]).await.unwrap();
    let heights: Vec<_> = leaves.iter().map(|leaf| leaf.height()).collect();
    assert_eq!(heights, [0, 2]);
    // Unsorted, overlapping, empty, inverted, and over the limit.
    let refused: [&[(u64, u64)]; 5] = [
        &[(2, 3), (0, 1)],
        &[(0, 2), (1, 3)],
        &[(1, 1), (2, 3)],
        &[(2, 3), (3, 2)],
        &[(0, 501)],
    ];
    for refused in refused {
        let refused: Vec<_> = refused
            .iter()
            .map(|&(start, end)| Range { start, end })
            .collect();
        let err = ranges(refused.clone()).await.unwrap_err();
        assert_eq!(err.status(), 400, "{refused:?}: {err}");
    }
    let refused = client
        .post::<Vec<BlockQueryData<SeqTypes>>>("availability/block/ranges")
        .body_json(&vec![0u64..50, 50..101])
        .unwrap()
        .send()
        .await
        .unwrap_err();
    assert_eq!(refused.status(), 400, "{refused}");
    let commons = client
        .post::<Vec<VidCommonQueryData<SeqTypes>>>("availability/vid/common/ranges")
        .body_json(&vec![1u64..2, 2..3])
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(commons.len(), 2);
}

/// What the service does not serve answers 501, with main's error body.
#[tokio::test]
async fn answers_what_it_does_not_serve_with_501() {
    let store = memory_store();
    save_blocks(&store, 1).await;
    let base = serve(&store).await;
    caught_up(&base, 1).await;
    let paths = [
        "availability/incorrect-encoding-proof/0/1",
        "node/vid/share/0",
        "node/participation/vote/current",
        "status/metrics",
        "status/keys",
    ];
    for (prefix, path) in PREFIXES
        .into_iter()
        .flat_map(|p| paths.map(|path| (p, path)))
    {
        let response = reqwest::get(base.join(&format!("{prefix}{path}")).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 501, "{prefix}{path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["Custom"]["status"], 501, "{prefix}{path}: {body}");
        let message = body["Custom"]["message"].as_str().unwrap();
        assert!(
            message.contains("does not serve"),
            "{prefix}{path}: {message}"
        );
    }
}

/// Blocks and payloads read back whole, by each name, in ranges and in streams, under each prefix.
#[tokio::test]
async fn serves_blocks_and_payloads() {
    let store = memory_store();
    let blocks = save_blocks(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    let whole = |block: &Block| {
        let header = block.item.proposal.block_header().clone();
        BlockQueryData::<SeqTypes>::new(header, block.payload.clone())
    };
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for block in &blocks {
            let expected = whole(block);
            let header = block.item.proposal.block_header();
            let height = header.height();
            let block_names = [
                height.to_string(),
                format!("hash/{}", header.commit()),
                format!("payload-hash/{}", header.payload_commitment()),
            ];
            for name in block_names {
                let read: BlockQueryData<SeqTypes> =
                    get(&client, &format!("availability/block/{name}")).await;
                assert_eq!(read, expected, "{prefix}{name}");
            }
            let payload = PayloadQueryData::from(expected.clone());
            let payload_names = [
                height.to_string(),
                format!("hash/{}", header.payload_commitment()),
                format!("block-hash/{}", header.commit()),
            ];
            for name in payload_names {
                let read: PayloadQueryData<SeqTypes> =
                    get(&client, &format!("availability/payload/{name}")).await;
                assert_eq!(read, payload, "{prefix}{name}");
            }
        }
        let range: Vec<BlockQueryData<SeqTypes>> = get(&client, "availability/block/1/3").await;
        assert_eq!(range, [whole(&blocks[1]), whole(&blocks[2])], "{prefix}");
        let range: Vec<PayloadQueryData<SeqTypes>> = get(&client, "availability/payload/0/2").await;
        let expected: Vec<_> = blocks[..2]
            .iter()
            .map(|block| PayloadQueryData::from(whole(block)))
            .collect();
        assert_eq!(range, expected, "{prefix}");
        let ranges = client
            .post::<Vec<BlockQueryData<SeqTypes>>>("availability/block/ranges")
            .body_json(&vec![0u64..1, 2..3])
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(ranges, [whole(&blocks[0]), whole(&blocks[2])], "{prefix}");
    }
    let unknown = Block::new(9, 190, &transactions(9)).await;
    let unknown = unknown.item.proposal.block_header();
    let missing = [
        "block/3".to_string(),
        "payload/3".to_string(),
        format!("block/hash/{}", unknown.commit()),
        format!("payload/hash/{}", unknown.payload_commitment()),
        format!("payload/block-hash/{}", unknown.commit()),
    ];
    for path in missing {
        let url = format!("v1/availability/{path}");
        assert_eq!(status(&base, &url).await, 404, "{path}");
    }
    for path in ["block/hash/nonsense", "payload/hash/nonsense"] {
        let url = format!("v1/availability/{path}");
        assert_eq!(status(&base, &url).await, 400, "{path}");
    }

    let client = client_of(&base);
    let mut stream = client
        .socket("availability/stream/blocks/1")
        .subscribe::<BlockQueryData<SeqTypes>>()
        .await
        .unwrap();
    let mut payloads = client
        .socket("availability/stream/payloads/2")
        .subscribe::<PayloadQueryData<SeqTypes>>()
        .await
        .unwrap();
    for expected in &blocks[1..] {
        let next = timeout(Duration::from_secs(10), stream.next()).await;
        assert_eq!(next.unwrap().unwrap().unwrap(), whole(expected));
    }
    let next = timeout(Duration::from_secs(10), payloads.next()).await;
    let expected = PayloadQueryData::from(whole(&blocks[2]));
    assert_eq!(next.unwrap().unwrap().unwrap(), expected);
    // Both wait for a block saved after they reach the newest height.
    let later = Block::new(3, 130, &transactions(3)).await;
    later.save(&store).await;
    let next = timeout(Duration::from_secs(10), stream.next()).await;
    assert_eq!(next.unwrap().unwrap().unwrap(), whole(&later));
    let next = timeout(Duration::from_secs(10), payloads.next()).await;
    let expected = PayloadQueryData::from(whole(&later));
    assert_eq!(next.unwrap().unwrap().unwrap(), expected);
}

/// Transactions, cut from whole blocks, read back as main's API builds them: by position and by
/// hash, with and without proofs, under each prefix, and in streams.
#[tokio::test]
async fn serves_transactions() {
    let store = memory_store();
    let blocks = save_mixed(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for block in &blocks {
            let whole = whole_block(block);
            let header = whole.header().clone();
            let common = VidCommonQueryData::<SeqTypes>::new(header, block.common.clone());
            let height = whole.height();
            let expected = transactions_of(block, None);
            for ((index, transaction), expected) in whole.enumerate().zip(expected) {
                let proof = whole.transaction_proof(&common, &index).unwrap();
                let with_proof = TransactionWithProofQueryData::new(expected.clone(), proof);
                let names = [
                    format!("{height}/{}", expected.index()),
                    format!("hash/{}", transaction.commit()),
                ];
                for name in names {
                    for suffix in ["", "/noproof"] {
                        let path = format!("availability/transaction/{name}{suffix}");
                        let read: TransactionQueryData<SeqTypes> = get(&client, &path).await;
                        assert_eq!(read, expected, "{prefix}{path}");
                    }
                    let path = format!("availability/transaction/{name}/proof");
                    let read: TransactionWithProofQueryData<SeqTypes> = get(&client, &path).await;
                    assert_eq!(read, with_proof, "{prefix}{path}");
                }
            }
        }
    }
    let unknown = Transaction::new(NamespaceId::from(9u32), vec![9; 3]).commit();
    let refusals = [
        ("transaction/0/3".to_string(), 404),
        ("transaction/0/3/proof".to_string(), 404),
        ("transaction/3/0".to_string(), 404),
        ("transaction/3/0/proof".to_string(), 404),
        (format!("transaction/hash/{unknown}"), 404),
        (format!("transaction/hash/{unknown}/proof"), 404),
        ("transaction/hash/nonsense".to_string(), 400),
    ];
    for (path, code) in refusals {
        let url = format!("v1/availability/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }

    let client = client_of(&base);
    let mut all = client
        .socket("availability/stream/transactions/1")
        .subscribe::<TransactionQueryData<SeqTypes>>()
        .await
        .unwrap();
    let mut second = client
        .socket("availability/stream/transactions/0/namespace/2")
        .subscribe::<TransactionQueryData<SeqTypes>>()
        .await
        .unwrap();
    for expected in blocks[1..]
        .iter()
        .flat_map(|block| transactions_of(block, None))
    {
        let next = timeout(Duration::from_secs(10), all.next()).await;
        assert_eq!(next.unwrap().unwrap().unwrap(), expected);
    }
    for expected in blocks
        .iter()
        .flat_map(|block| transactions_of(block, Some(2)))
    {
        let next = timeout(Duration::from_secs(10), second.next()).await;
        assert_eq!(next.unwrap().unwrap().unwrap(), expected);
    }
    // Block 3 repeats a transaction of block 0 and has no namespace 2.
    let repeated = mixed(0).remove(0);
    let later = [
        Block::new(3, 130, std::slice::from_ref(&repeated)).await,
        Block::new(4, 140, &mixed(4)).await,
    ];
    for block in &later {
        block.save(&store).await;
    }
    for expected in later.iter().flat_map(|block| transactions_of(block, None)) {
        let next = timeout(Duration::from_secs(10), all.next()).await;
        assert_eq!(next.unwrap().unwrap().unwrap(), expected);
    }
    for expected in transactions_of(&later[1], Some(2)) {
        let next = timeout(Duration::from_secs(10), second.next()).await;
        assert_eq!(next.unwrap().unwrap().unwrap(), expected);
    }
    let path = format!("availability/transaction/hash/{}", repeated.commit());
    let read: TransactionQueryData<SeqTypes> = get(&client, &path).await;
    assert_eq!(read.block_height(), 0, "the earliest block holding it");
}

/// Namespace proofs, cut from whole blocks, verify to their namespace's transactions: by each
/// block name, for a namespace a block lacks, in ranges, under each prefix, and in a stream.
#[tokio::test]
async fn serves_namespace_proofs() {
    let store = memory_store();
    let blocks = save_mixed(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let mut singles = Vec::new();
        for block in &blocks {
            let header = block.item.proposal.block_header();
            let height = header.height();
            for namespace in [1u32, 2] {
                let names = [
                    height.to_string(),
                    format!("hash/{}", header.commit()),
                    format!("payload-hash/{}", header.payload_commitment()),
                ];
                for name in names {
                    let path = format!("availability/block/{name}/namespace/{namespace}");
                    let read: NamespaceProofQueryData = get(&client, &path).await;
                    assert_verifies(block, &read, namespace);
                    if namespace == 1 && name == height.to_string() {
                        singles.push(read);
                    }
                }
            }
            let path = format!("availability/block/{height}/namespace/3");
            let read: NamespaceProofQueryData = get(&client, &path).await;
            assert_eq!(read.proof, None, "{prefix}{path}");
            assert!(read.transactions.is_empty(), "{prefix}{path}");
        }
        let range: Vec<NamespaceProofQueryData> =
            get(&client, "availability/block/0/3/namespace/1").await;
        assert_eq!(range, singles, "{prefix}");
    }
    let unknown = Block::new(9, 190, &mixed(9)).await;
    let unknown = unknown.item.proposal.block_header();
    let refusals = [
        ("block/3/namespace/1".to_string(), 404),
        (format!("block/hash/{}/namespace/1", unknown.commit()), 404),
        (
            format!(
                "block/payload-hash/{}/namespace/1",
                unknown.payload_commitment()
            ),
            404,
        ),
        ("block/hash/nonsense/namespace/1".to_string(), 400),
        ("block/0/0/namespace/1".to_string(), 400),
        ("block/2/1/namespace/1".to_string(), 400),
        ("block/0/101/namespace/1".to_string(), 400),
    ];
    for (path, code) in refusals {
        let url = format!("v1/availability/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }

    let mut proofs = client_of(&base)
        .socket("availability/stream/blocks/1/namespace/1")
        .subscribe::<NamespaceProofQueryData>()
        .await
        .unwrap();
    for block in &blocks[1..] {
        let next = timeout(Duration::from_secs(10), proofs.next()).await;
        assert_verifies(block, &next.unwrap().unwrap().unwrap(), 1);
    }
    let later = Block::new(3, 130, &mixed(3)).await;
    later.save(&store).await;
    let next = timeout(Duration::from_secs(10), proofs.next()).await;
    assert_verifies(&later, &next.unwrap().unwrap().unwrap(), 1);
}

/// Saves `count` blocks of [`mixed`] transactions from height 0.
async fn save_mixed(store: &LocalStore, count: u64) -> Vec<Block> {
    let mut blocks = Vec::new();
    for height in 0..count {
        let block = Block::new(height, 100 + 10 * height, &mixed(height)).await;
        block.save(store).await;
        blocks.push(block);
    }
    blocks
}

/// Checks that `read` proves `namespace` of `block` and carries its transactions.
fn assert_verifies(block: &Block, read: &NamespaceProofQueryData, namespace: u32) {
    let header = block.item.proposal.block_header();
    let proof = read.proof.as_ref().expect("a proof");
    let commitment = header.payload_commitment();
    let verified = proof.verify(header.ns_table(), &commitment, &block.common);
    let (transactions, id) = verified.expect("the proof verifies");
    assert_eq!(id, NamespaceId::from(namespace));
    assert_eq!(transactions, namespace_transactions(block, namespace));
    assert_eq!(read.transactions, transactions);
}

/// The transactions of `block`, those of `namespace` only if given, as main's API builds them.
fn transactions_of(block: &Block, namespace: Option<u32>) -> Vec<TransactionQueryData<SeqTypes>> {
    let whole = whole_block(block);
    let mut transactions = Vec::new();
    for (position, (index, transaction)) in whole.enumerate().enumerate() {
        if namespace.is_some_and(|ns| transaction.namespace() != NamespaceId::from(ns)) {
            continue;
        }
        let read = TransactionQueryData::new(transaction, &whole, &index, position as u64);
        transactions.push(read.unwrap());
    }
    transactions
}

/// The transactions of `namespace` that [`mixed`] put in `block`, in order.
fn namespace_transactions(block: &Block, namespace: u32) -> Vec<Transaction> {
    let height = block.item.proposal.block_header().height();
    let namespace = NamespaceId::from(namespace);
    let sent = mixed(height).into_iter();
    sent.filter(|transaction| transaction.namespace() == namespace)
        .collect()
}

/// Three transactions at `height`, in namespaces 1, 2 and 1.
fn mixed(height: u64) -> Vec<Transaction> {
    let byte = height as u8;
    vec![
        Transaction::new(NamespaceId::from(1u32), vec![byte; 10]),
        Transaction::new(NamespaceId::from(2u32), vec![byte + 10; 20]),
        Transaction::new(NamespaceId::from(1u32), vec![byte + 20; 5]),
    ]
}

/// `block` with its payload, as v1 serves it.
fn whole_block(block: &Block) -> BlockQueryData<SeqTypes> {
    let header = block.item.proposal.block_header().clone();
    BlockQueryData::new(header, block.payload.clone())
}

/// The node and status routes answer from the store: heights, header windows, stake tables,
/// validators and block rewards.
#[tokio::test]
async fn serves_the_node_and_status_routes() {
    let store = memory_store();
    save_blocks(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    let client = V1Client::new(base.join("v1/").unwrap());

    assert_eq!(get::<u64>(&client, "node/block-height").await, 3);
    let window: TimeWindowQueryData<Header<SeqTypes>> =
        get(&client, "node/header/window/from/0/115").await;
    assert_eq!(window.window.len(), 2);
    assert!(window.prev.is_none() && window.next.is_some());
    let window: TimeWindowQueryData<Header<SeqTypes>> =
        get(&client, "node/header/window/105/118").await;
    assert_eq!(window.window.len(), 1);
    assert!(window.prev.is_some() && window.next.is_some());
    let limits: node::Limits = get(&client, "node/limits").await;
    assert_eq!(limits.window_limit, 500);

    // The newest height, 2, is in epoch 1.
    let epoch = EpochNumber::new(1);
    store.save_stake_table(epoch, &committee()).await.unwrap();
    let table: Vec<PeerConfig<SeqTypes>> = get(&client, "node/stake-table/1").await;
    assert_eq!(table, committee());
    let current: Value = get(&client, "node/stake-table/current").await;
    assert_eq!(current["epoch"], 1, "{current}");
    assert_eq!(current["stake_table"].as_array().unwrap().len(), 4);
    // Main's API answers 500 for every failure of the stake table.
    assert_eq!(status(&base, "v1/node/stake-table/2").await, 500);

    let mut registered: Vec<_> = (0..3)
        .map(|_| RegisteredValidator::<BLSPubKey>::mock())
        .collect();
    let mut update = EpochMembership::default();
    let authenticated: AuthenticatedValidatorMap = registered
        .iter()
        .map(|validator| (validator.account, AuthenticatedValidator::mock()))
        .collect();
    update.stake = Some((
        authenticated.clone(),
        Some(RewardAmount(U256::from(5))),
        None,
        SchemeId::Bls,
    ));
    update.validators = Some(
        registered
            .iter()
            .map(|validator| (validator.account, validator.clone()))
            .collect(),
    );
    store.save_membership(epoch, update).await.unwrap();
    let validators: AuthenticatedValidatorMap = get(&client, "node/validators/1").await;
    assert_eq!(validators.len(), authenticated.len());
    assert_eq!(status(&base, "v1/node/validators/2").await, 500);
    registered.sort_by_key(|validator| validator.account);
    let page: Vec<RegisteredValidator<BLSPubKey>> =
        get(&client, "node/all-validators/1/1/10").await;
    assert_eq!(page, registered[1..]);
    let none: Vec<RegisteredValidator<BLSPubKey>> =
        get(&client, "node/all-validators/2/0/10").await;
    assert!(none.is_empty());
    assert_eq!(status(&base, "v1/node/all-validators/1/0/1001").await, 400);
    let reward: Option<RewardAmount> = get(&client, "node/block-reward/epoch/1").await;
    assert_eq!(reward, Some(RewardAmount(U256::from(5))));
    let reward: Option<RewardAmount> = get(&client, "node/block-reward/epoch/2").await;
    assert_eq!(reward, None);

    assert_eq!(get::<u64>(&client, "status/block-height").await, 3);
    let since: u64 = get(&client, "status/time-since-last-decide").await;
    assert!(since > 1_000_000, "{since}");
    assert_eq!(status(&base, "v1/status/success-rate").await, 200);
}

/// Counts and sizes cover the stored heights asked for. As in main's API, a height past the newest
/// is not found, and a namespace that cannot be in a namespace table has nothing.
#[tokio::test]
async fn counts_transactions_and_payload_bytes() {
    let store = memory_store();
    save_blocks(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let counts = [
        ("", 3),
        ("/1", 2),
        ("/1/2", 2),
        ("/namespace/1", 3),
        ("/namespace/1/0", 1),
        ("/namespace/1/1/2", 2),
        ("/namespace/2", 0),
        ("/namespace/4294967296", 0),
    ];
    for (path, count) in counts {
        let read: u64 = get(&client, &format!("node/transactions/count{path}")).await;
        assert_eq!(read, count, "{path}");
    }
    let one: u64 = get(&client, "node/payloads/size/1/1").await;
    assert!(one > 0);
    for path in ["", "/2", "/0/2", "/namespace/1", "/namespace/1/0/2"] {
        let read: u64 = get(&client, &format!("node/payloads/size{path}")).await;
        assert_eq!(read, 3 * one, "{path}");
    }
    assert_eq!(
        get::<u64>(&client, "node/payloads/total-size").await,
        3 * one
    );
    assert_eq!(
        get::<u64>(&client, "node/payloads/size/namespace/2").await,
        0
    );
    assert_eq!(get::<u64>(&client, "node/transactions/count/2/1").await, 0);
    let past = [
        "transactions/count/3",
        "transactions/count/namespace/1/3",
        "transactions/count/5/2",
        "payloads/size/0/3",
    ];
    for path in past {
        let url = format!("v1/node/{path}");
        assert_eq!(status(&base, &url).await, 404, "{path}");
    }

    // A height whose payload is not indexed yet is not counted, as main's API does not count a
    // height before it aggregates it.
    let item = item_at(3).await;
    store.save_block(&item, &Parts::default()).await.unwrap();
    caught_up(&base, 4).await;
    assert_eq!(status(&base, "v1/node/transactions/count/3").await, 404);
    assert_eq!(get::<u64>(&client, "node/transactions/count").await, 3);
}

/// The sync status describes the store, and the oldest block and leaf are at its first height.
#[tokio::test]
async fn serves_the_sync_status_and_the_oldest_block_and_leaf() {
    let store = memory_store();
    let base = serve(&store).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let none: Option<LeafQueryData<SeqTypes>> = get(&client, "node/oldest-leaf").await;
    assert!(none.is_none());
    let none: Option<BlockQueryData<SeqTypes>> = get(&client, "node/oldest-block").await;
    assert!(none.is_none());

    let blocks = save_blocks(&store, 2).await;
    caught_up(&base, 2).await;
    let status: SyncStatusQueryData = get(&client, "node/sync-status").await;
    let missing = [&status.blocks, &status.leaves, &status.vid_common].map(|s| s.missing);
    assert_eq!(missing, [0; 3], "{status:?}");
    assert_eq!(status.pruned_height, None);
    let leaf: Option<LeafQueryData<SeqTypes>> = get(&client, "node/oldest-leaf").await;
    assert_eq!(leaf.unwrap().height(), 0);
    let block: Option<BlockQueryData<SeqTypes>> = get(&client, "node/oldest-block").await;
    let block = block.unwrap();
    assert_eq!(block.header(), blocks[0].item.proposal.block_header());
    assert_eq!(block.payload(), &blocks[0].payload);
}

/// A submission is handed to consensus and answered with the transaction's hash. One consensus
/// refuses is a 400, one it has no room for a 503, and one it cannot be reached for a 500, as in
/// main's API.
#[tokio::test]
async fn submits_to_consensus() {
    let store = memory_store();
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let consensus = format!("http://{}", incoming.local_addr().unwrap());
    tokio::spawn(
        Server::builder()
            .add_service(TransactionsServer::new(Consensus))
            .serve_with_incoming(incoming),
    );
    let base = serve_with(&store, &consensus.parse().unwrap(), network_config()).await;
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let transaction = Transaction::new(NamespaceId::from(1u32), vec![1, 2, 3]);
        let hash: Commitment<Transaction> = client
            .post("submit/submit")
            .body_json(&transaction)
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(hash, transaction.commit(), "{prefix}");
    }
    let client = V1Client::new(base.join("v1/").unwrap());
    for (namespace, expected) in [(2u32, 400), (3, 503)] {
        let transaction = Transaction::new(NamespaceId::from(namespace), vec![1]);
        let refused = client
            .post::<Commitment<Transaction>>("submit/submit")
            .body_json(&transaction)
            .unwrap()
            .send()
            .await
            .unwrap_err();
        assert_eq!(refused.status(), expected, "{refused}");
    }

    let unreachable = serve(&store).await;
    let client = V1Client::new(unreachable.join("v1/").unwrap());
    let transaction = Transaction::new(NamespaceId::from(1u32), vec![1]);
    let refused = client
        .post::<Commitment<Transaction>>("submit/submit")
        .body_json(&transaction)
        .unwrap()
        .send()
        .await
        .unwrap_err();
    assert_eq!(refused.status(), 500, "{refused}");
}

/// A consensus node that takes transactions of namespace 1, refuses those of namespace 2 and has
/// no room for any other.
struct Consensus;

#[tonic::async_trait]
impl Transactions for Consensus {
    async fn submit_transaction(
        &self,
        request: tonic::Request<SubmitTransactionRequest>,
    ) -> Result<tonic::Response<SubmitTransactionResponse>, tonic::Status> {
        let Some(Sent::EspressoTransaction(bytes)) = request.into_inner().transaction else {
            return Err(tonic::Status::invalid_argument("not a transaction"));
        };
        let transaction: Transaction = bincode::deserialize(&bytes).unwrap();
        match u32::from(transaction.namespace()) {
            1 => Ok(tonic::Response::new(SubmitTransactionResponse {})),
            2 => Err(tonic::Status::invalid_argument("refused")),
            _ => Err(tonic::Status::resource_exhausted("full")),
        }
    }
}

/// The fixed block reward follows from the initial supply known for mainnet and decaf. It is
/// `null` before any block and without a stake table contract, and not served on other networks.
#[tokio::test]
async fn serves_the_known_fixed_block_reward() {
    let store = memory_store();
    let base = serve(&store).await;
    let reward: Option<RewardAmount> = get(&client_of(&base), "node/block-reward").await;
    assert_eq!(reward, None);

    let networks = [
        (
            MAINNET_CHAIN_ID,
            "0xcef474d372b5b09defe2af187bf17338dc704451",
            6_830_289_193_302_891_933u128,
        ),
        (
            DECAF_CHAIN_ID,
            "0x40304fbe94d5e7d1492dd90c53a2d63e8506a037",
            19_025_875_190_258_751_902u128,
        ),
    ];
    for (chain_id, contract, reward) in networks {
        let base = serve_chain(chain_id, Some(contract.parse().unwrap())).await;
        for prefix in PREFIXES {
            let client = V1Client::new(base.join(prefix).unwrap());
            let read: Option<RewardAmount> = get(&client, "node/block-reward").await;
            assert_eq!(read, Some(RewardAmount(U256::from(reward))), "{prefix}");
        }
    }

    let base = serve_chain(MAINNET_CHAIN_ID, None).await;
    let reward: Option<RewardAmount> = get(&client_of(&base), "node/block-reward").await;
    assert_eq!(reward, None);
    let other = address!("0x0000000000000000000000000000000000000001");
    let base = serve_chain(ChainId::from(35353u64), Some(other)).await;
    for prefix in PREFIXES {
        let path = format!("{prefix}node/block-reward");
        assert_eq!(status(&base, &path).await, 501, "{path}");
    }
}

/// The DA committee of an epoch is the genesis file's that the chain runs by then, for an epoch
/// main's nodes hold from their start or whose stake table the store keeps. Before any block the
/// current one is the genesis DA committee, of its members with stake, without an epoch.
#[tokio::test]
async fn serves_the_da_committees_of_the_genesis_file() {
    let members = committee();
    let genesis: Vec<_> = members[2..].to_vec();
    let mut unstaked = members[0].clone();
    unstaked.stake_table_entry = PubKey::generated_from_seed_indexed([1; 32], 0)
        .0
        .stake_table_entry(U256::ZERO);
    let early = Version { major: 0, minor: 1 };
    let mut config = network_config();
    config.config.known_da_nodes = [genesis.clone(), vec![unstaked]].concat();
    config.config.da_committees = vec![
        VersionedDaCommittee {
            start_version: early,
            start_epoch: 3,
            committee: members[..1].to_vec(),
        },
        // Of two starting together, the later in the file counts.
        VersionedDaCommittee {
            start_version: early,
            start_epoch: 3,
            committee: members[..2].to_vec(),
        },
        // The chain does not run this version yet.
        VersionedDaCommittee {
            start_version: Version {
                major: 99,
                minor: 0,
            },
            start_epoch: 1,
            committee: Vec::new(),
        },
    ];
    let store = memory_store();
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let base = serve_with(&store, &consensus, config).await;
    let client = client_of(&base);
    let current: StakeTableWithEpochNumber<SeqTypes> =
        get(&client, "node/da-stake-table/current").await;
    assert_eq!(
        (current.epoch, current.stake_table),
        (None, genesis.clone())
    );
    // Epochs 0 and 1, and the first epoch, 1, and the one after, are held from the start.
    for epoch in 0..3 {
        let da: Vec<PeerConfig<SeqTypes>> =
            get(&client, &format!("node/da-stake-table/{epoch}")).await;
        assert_eq!(da, genesis, "{epoch}");
    }

    save_blocks(&store, 3).await;
    caught_up(&base, 3).await;
    let da: Vec<PeerConfig<SeqTypes>> = get(&client, "node/da-stake-table/3").await;
    assert!(da.is_empty());
    store
        .save_stake_table(EpochNumber::new(3), &members)
        .await
        .unwrap();
    let da: Vec<PeerConfig<SeqTypes>> = get(&client, "node/da-stake-table/3").await;
    assert_eq!(da, members[..2]);
    let da: Vec<PeerConfig<SeqTypes>> = get(&client, "node/da-stake-table/1").await;
    assert_eq!(da, genesis);
    // The newest height, 2, is in epoch 1.
    let current: StakeTableWithEpochNumber<SeqTypes> =
        get(&client, "node/da-stake-table/current").await;
    assert_eq!(current.epoch, Some(EpochNumber::new(1)));
    assert_eq!(current.stake_table, genesis);
}

/// Serves the API over a store with one block of a chain with `chain_id` and
/// `stake_table_contract`, returning its base URL.
async fn serve_chain(chain_id: ChainId, stake_table_contract: Option<Address>) -> Url {
    let chain_config = ChainConfig {
        chain_id,
        stake_table_contract,
        ..NodeState::mock().chain_config
    };
    let mut instance = NodeState::mock().with_chain_config(chain_config);
    instance.genesis_header.chain_config = chain_config;
    let store = memory_store();
    let item = item_on(instance, 0).await;
    store.save_block(&item, &Parts::default()).await.unwrap();
    let base = serve(&store).await;
    caught_up(&base, 1).await;
    base
}

/// A client of the API at `base` under `/v1`.
fn client_of(base: &Url) -> V1Client {
    V1Client::new(base.join("v1/").unwrap())
}

/// The streams send each height from the one asked for, and wait for the next.
#[tokio::test]
async fn streams_leaves_headers_and_vid_common() {
    let store = memory_store();
    let blocks = save_blocks(&store, 2).await;
    let base = serve(&store).await;
    caught_up(&base, 2).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let mut leaves = client
        .socket("availability/stream/leaves/1")
        .subscribe::<LeafQueryData<SeqTypes>>()
        .await
        .unwrap();
    let headers = client
        .socket("availability/stream/headers/0")
        .subscribe::<Header<SeqTypes>>()
        .await
        .unwrap();
    let commons = client
        .socket("availability/stream/vid/common/0")
        .subscribe::<VidCommonQueryData<SeqTypes>>()
        .await
        .unwrap();
    let leaf = timeout(Duration::from_secs(10), leaves.next()).await;
    assert_eq!(leaf.unwrap().unwrap().unwrap().height(), 1);
    let next = Block::new(2, 120, &transactions(2)).await;
    next.save(&store).await;
    let leaf = timeout(Duration::from_secs(10), leaves.next()).await;
    assert_eq!(leaf.unwrap().unwrap().unwrap().height(), 2);
    let headers: Vec<_> = headers.take(3).try_collect().await.unwrap();
    let expected: Vec<_> = blocks
        .iter()
        .chain([&next])
        .map(|block| block.item.proposal.block_header().clone())
        .collect();
    assert_eq!(headers, expected);
    let commons: Vec<_> = commons.take(3).try_collect().await.unwrap();
    assert_eq!(commons.last().unwrap().common(), &next.common);
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let mut leaves = client
            .socket("availability/stream/leaves/0")
            .subscribe::<LeafQueryData<SeqTypes>>()
            .await
            .unwrap_or_else(|err| panic!("{prefix}: {err}"));
        let leaf = timeout(Duration::from_secs(10), leaves.next()).await;
        assert_eq!(leaf.unwrap().unwrap().unwrap().height(), 0, "{prefix}");
    }
}

/// The state relay server and the light client prover read the stake tables, the hotshot config
/// and the state certificates from the v1 API, under each prefix they may be given. A height
/// without a certificate that decided it directly is not found.
#[tokio::test]
async fn the_relay_server_and_the_prover_read_the_v1_api() {
    let store = memory_store();
    let epoch = 2;
    store
        .save_stake_table(EpochNumber::new(epoch), &committee())
        .await
        .unwrap();
    let root = root_block_in_epoch(epoch, EPOCH_HEIGHT);
    store
        .save_block(&item_at(root).await, &Parts::default())
        .await
        .unwrap();
    let cert = LightClientStateUpdateCertificateV2::<SeqTypes> {
        epoch: EpochNumber::new(epoch),
        light_client_state: Default::default(),
        next_stake_table_state: Default::default(),
        signatures: Vec::<(StateVerKey, _, _)>::new(),
        auth_root: Default::default(),
    };
    let parts = Parts {
        state_cert: Some(cert.clone()),
        ..Default::default()
    };
    store
        .save_parts(BlockNumber::new(root), &parts)
        .await
        .unwrap();
    let base = serve(&store).await;
    for prefix in PREFIXES {
        let url = base.join(prefix).unwrap();
        let config = fetch_epoch_config_from_sequencer(&url).await.unwrap();
        assert_eq!(config, (EPOCH_HEIGHT, 1), "{prefix}");
        let table = fetch_stake_table_from_sequencer(&url, Some(EpochNumber::new(epoch)))
            .await
            .unwrap();
        assert_eq!(table.0, committee(), "{prefix}");
        let client = V1Client::new(url);
        let read: StateCertQueryDataV2<SeqTypes> =
            get(&client, &format!("availability/state-cert-v2/{epoch}")).await;
        assert_eq!(read.0, cert, "{prefix}");
        let read: StateCertQueryDataV1<SeqTypes> =
            get(&client, &format!("availability/state-cert/{epoch}")).await;
        assert_eq!(
            read,
            StateCertQueryDataV1::from(StateCertQueryDataV2(cert.clone()))
        );
    }
    for path in ["state-cert", "state-cert-v2"] {
        let missing = format!("v1/availability/{path}/3");
        assert_eq!(status(&base, &missing).await, 404, "{path}");
    }
    let cert2 = format!("v1/availability/cert2/{root}");
    assert_eq!(status(&base, &cert2).await, 404);
}

/// A height's Certificate2 is served from its part.
#[tokio::test]
async fn serves_a_cert2() {
    let store = memory_store();
    let item = item_at(4).await;
    let cert2 = cert2(&item.proposal, &[0]);
    let parts = Parts {
        cert2: Some(cert2.clone()),
        ..Default::default()
    };
    store.save_block(&item, &parts).await.unwrap();
    let base = serve(&store).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let read: Certificate2<SeqTypes> = get(&client, "availability/cert2/4").await;
    assert_eq!(read, cert2);
}

/// Without `with_v1`, the v1 routes are not served.
#[tokio::test]
async fn serves_no_v1_unless_asked() {
    let store = memory_store();
    save_blocks(&store, 1).await;
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let service = ApiService::new(Arc::new(store.clone()), &consensus, EPOCH_HEIGHT).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base: Url = format!("http://{}/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    tokio::spawn(service.serve(listener));
    for path in [
        "v1/availability/leaf/0",
        "availability/leaf/0",
        "v1/status/block-height",
    ] {
        assert_eq!(status(&base, path).await, 404, "{path}");
    }
}

/// Saves the blocks from 0 to `count`, at 100 seconds and ten more for each height after.
async fn save_blocks(store: &LocalStore, count: u64) -> Vec<Block> {
    let mut blocks = Vec::new();
    for height in 0..count {
        let block = Block::new(height, 100 + 10 * height, &transactions(height)).await;
        block.save(store).await;
        blocks.push(block);
    }
    blocks
}

fn transactions(height: u64) -> Vec<Transaction> {
    vec![Transaction::new(
        NamespaceId::from(1u32),
        vec![height as u8; 10],
    )]
}

fn committee() -> Vec<PeerConfig<SeqTypes>> {
    (0..4)
        .map(|i| PeerConfig {
            stake_table_entry: PubKey::generated_from_seed_indexed([0; 32], i)
                .0
                .stake_table_entry(U256::from(100)),
            state_ver_key: StateKeyPair::generate_from_seed_indexed([0; 32], i).ver_key(),
            connect_info: None,
        })
        .collect()
}

/// Serves the API over `store` as `--compat` does, with the v1 API, returning its base URL. Its
/// consensus node cannot be reached: nothing listens on port 1.
async fn serve(store: &LocalStore) -> Url {
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    serve_with(store, &consensus, network_config()).await
}

/// Serves the API over `store` as `--compat` does, with the v1 API, the consensus node at
/// `consensus` and the network config `config`, returning its base URL.
async fn serve_with(store: &LocalStore, consensus: &Url, config: NetworkConfig<SeqTypes>) -> Url {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let service = ApiService::new(store.clone(), consensus, EPOCH_HEIGHT)
        .unwrap()
        .with_compat(Compat::new(store, config))
        .with_main_nodes()
        .with_v1();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(service.serve(listener));
    url.parse().unwrap()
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

/// Serves the v1 API over `store`, reading L1 through `l1`, if given.
async fn serve_with_l1(store: &LocalStore, l1: Option<Url>) -> Url {
    let store: Arc<dyn Store> = Arc::new(store.clone());
    let consensus = "http://127.0.0.1:1".parse().unwrap();
    let mut service = ApiService::new(store.clone(), &consensus, EPOCH_HEIGHT)
        .unwrap()
        .with_compat(Compat::new(store.clone(), network_config()))
        .with_main_nodes()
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

/// The network config of the tests: [`committee`] is the genesis stake table and DA committee.
fn network_config() -> NetworkConfig<SeqTypes> {
    let mut config = NetworkConfig::<SeqTypes>::default();
    config.config.known_nodes_with_stake = committee();
    config.config.known_da_nodes = committee();
    config.config.epoch_height = EPOCH_HEIGHT;
    config.config.epoch_start_block = 1;
    config
}

/// Waits until the API at `base` serves `height` heights.
async fn caught_up(base: &Url, height: u64) {
    let client = V1Client::new(base.join("v1/").unwrap());
    timeout(Duration::from_secs(10), async {
        while client.get::<u64>("status/block-height").send().await.ok() != Some(height) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// What `client` answers at `path`.
async fn get<T: serde::de::DeserializeOwned>(client: &V1Client, path: &str) -> T {
    client
        .get::<T>(path)
        .send()
        .await
        .unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// The status code of `path` at `base`.
async fn status(base: &Url, path: &str) -> u16 {
    reqwest::get(base.join(path).unwrap())
        .await
        .unwrap()
        .status()
        .as_u16()
}
