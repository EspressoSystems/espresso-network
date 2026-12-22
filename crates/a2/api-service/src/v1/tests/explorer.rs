//! The v1 explorer routes, against what main's explorer makes of the same blocks.
//!
//! The expected answers come from main's conversions of whole blocks, and the transaction lists
//! from main's listing, as its queries rank and select transactions.

use std::cmp::Reverse;

use committable::{Commitment, Committable};
use espresso_types::{Header, NamespaceId, SeqTypes, Transaction};
use hotshot_query_service_types::{
    HeightIndexed,
    availability::BlockQueryData,
    explorer::{
        BlockDetail, BlockSummary, TransactionDetailResponse, TransactionSummary,
        traits::ExplorerTransaction,
    },
};
use serde_json::{Value, json};
use store_api::Store;
use store_service::LocalStore;
use tagged_base64::TaggedBase64;

use super::{PREFIXES, V1Client, caught_up, get, serve, status};
use crate::tests::{Block, memory_store};

/// How many blocks the tests store.
const BLOCKS: u64 = 6;

/// A namespace of every block with transactions, sent before [`LOW`].
const HIGH: u32 = 9;

/// A namespace of every block with transactions, sent after [`HIGH`].
const LOW: u32 = 7;

/// The block routes answer as main's do: by height and hash, the latest, and runs of summaries
/// newest first.
#[tokio::test]
async fn serves_blocks() {
    let (store, blocks) = chain().await;
    let base = serve(&store).await;
    caught_up(&base, BLOCKS).await;
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for block in &blocks {
            let expected = json!({ "block_detail": detail(block) });
            let path = format!("explorer/block/{}", block.height());
            assert_eq!(
                get::<Value>(&client, &path).await,
                expected,
                "{prefix}{path}"
            );
            let path = format!("explorer/block/hash/{}", block.hash());
            assert_eq!(
                get::<Value>(&client, &path).await,
                expected,
                "{prefix}{path}"
            );
        }
        for (path, from, limit) in [
            ("explorer/blocks/latest/3".to_string(), BLOCKS - 1, 3),
            ("explorer/blocks/latest/100".to_string(), BLOCKS - 1, 100),
            ("explorer/blocks/2/2".to_string(), 2, 2),
            ("explorer/blocks/99/1".to_string(), BLOCKS - 1, 1),
            (format!("explorer/blocks/{}/2", i64::MAX), BLOCKS - 1, 2),
        ] {
            let expected = summaries(&blocks, from, limit);
            let expected = json!({ "block_summaries": expected });
            assert_eq!(
                get::<Value>(&client, &path).await,
                expected,
                "{prefix}{path}"
            );
        }
    }
    let unknown = Commitment::<Header>::from_raw([7; 32]);
    let client = V1Client::new(base.join("v1/").unwrap());
    let path = format!("explorer/blocks/{}/2", u64::MAX);
    let expected = json!({ "block_summaries": [] });
    assert_eq!(get::<Value>(&client, &path).await, expected, "{path}");
    for (path, code) in [
        (format!("explorer/block/{BLOCKS}"), 404),
        (format!("explorer/block/hash/{unknown}"), 404),
        ("explorer/block/hash/nonsense".to_string(), 400),
        ("explorer/blocks/latest/0".to_string(), 400),
        ("explorer/blocks/latest/101".to_string(), 400),
        ("explorer/blocks/2/0".to_string(), 400),
    ] {
        assert_eq!(status(&base, &format!("v1/{path}")).await, code, "{path}");
    }
}

/// Blocks whose payload the store does not describe yet are left out: the latest block is the
/// newest described one.
#[tokio::test]
async fn skips_blocks_without_payloads() {
    let (store, blocks) = chain().await;
    for height in BLOCKS..BLOCKS + 40 {
        let block = Block::new(height, 100 + 10 * height, &[transaction(LOW, height, 0)]).await;
        store
            .save_block(&block.item, &Default::default())
            .await
            .unwrap();
    }
    let base = serve(&store).await;
    caught_up(&base, BLOCKS + 40).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let last = blocks.last().unwrap();
    let read: Value = get(&client, "explorer/explorer-summary").await;
    assert_eq!(
        read["explorer_summary"]["latest_block"],
        json!(detail(last))
    );
    let expected = json!(summaries(&blocks, BLOCKS - 1, 10));
    assert_eq!(read["explorer_summary"]["latest_blocks"], expected);
    for path in ["explorer/blocks/latest/3", "explorer/blocks/30/3"] {
        let expected = json!({ "block_summaries": summaries(&blocks, BLOCKS - 1, 3) });
        assert_eq!(get::<Value>(&client, path).await, expected, "{path}");
    }
    let path = format!("v1/explorer/block/{}", BLOCKS + 1);
    assert_eq!(status(&base, &path).await, 404);
}

/// Transaction summaries are those main's explorer lists, for every target, filter, limit and
/// offset: the blocks of the transactions ranked at or before the target, each in payload order
/// reversed.
#[tokio::test]
async fn lists_transactions_as_main() {
    let (store, blocks) = chain().await;
    let base = serve(&store).await;
    caught_up(&base, BLOCKS).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let repeated = transaction(HIGH, 2, 0).commit();
    let unknown = Transaction::new(NamespaceId::from(3u32), vec![3]).commit();
    let mut targets = vec![("latest".to_string(), Target::Latest)];
    for height in 0..=BLOCKS {
        for offset in [0, 1, 3, 9] {
            let path = format!("from/{height}/{offset}");
            targets.push((path, Target::At(height, offset)));
        }
    }
    for hash in [repeated, transaction(LOW, 5, 1).commit(), unknown] {
        targets.push((format!("hash/{hash}"), Target::Hash(hash)));
    }
    let filters = [
        (String::new(), Filter::None),
        ("/block/2".to_string(), Filter::Block(2)),
        ("/block/3".to_string(), Filter::Block(3)),
        (format!("/namespace/{LOW}"), Filter::Namespace(LOW)),
        (format!("/namespace/{HIGH}"), Filter::Namespace(HIGH)),
        ("/namespace/5".to_string(), Filter::Namespace(5)),
    ];
    for (target_path, target) in &targets {
        for limit in [1, 2, 5, 100] {
            for (filter_path, filter) in &filters {
                let path = match target_path.split_once('/') {
                    Some(("from", rest)) => format!("transactions/from/{rest}/{limit}"),
                    Some(("hash", rest)) => format!("transactions/hash/{rest}/{limit}"),
                    _ => format!("transactions/latest/{limit}"),
                };
                let path = format!("explorer/{path}{filter_path}");
                let expected = listed(&blocks, *target, limit, *filter);
                let expected = json!({ "transaction_summaries": expected });
                assert_eq!(get::<Value>(&client, &path).await, expected, "{path}");
            }
        }
    }
    for (path, code) in [
        ("transactions/latest/0".to_string(), 400),
        ("transactions/latest/101".to_string(), 400),
        (format!("transactions/from/1/{}/1", i64::MAX), 400),
        ("transactions/hash/nonsense/1".to_string(), 400),
    ] {
        assert_eq!(
            status(&base, &format!("v1/explorer/{path}")).await,
            code,
            "{path}"
        );
    }
}

/// A transaction's detail is main's: the one at a position, or the first copy in the newest block
/// that holds a hash.
#[tokio::test]
async fn details_transactions_as_main() {
    let (store, blocks) = chain().await;
    let base = serve(&store).await;
    caught_up(&base, BLOCKS).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let mut cases = Vec::new();
    for block in &blocks {
        for offset in 0..block.num_transactions() as usize {
            let path = format!("explorer/transaction/{}/{offset}", block.height());
            cases.push((path, tx_detail(block, offset)));
        }
    }
    let repeated = transaction(HIGH, 2, 0).commit();
    let path = format!("explorer/transaction/hash/{repeated}");
    let mut in_4 = blocks[4].enumerate().map(|(_, tx)| tx.commit());
    cases.push((
        path,
        tx_detail(&blocks[4], in_4.position(|tx| tx == repeated).unwrap()),
    ));
    for (path, expected) in cases {
        let expected = json!({ "transaction_detail": expected });
        assert_eq!(get::<Value>(&client, &path).await, expected, "{path}");
    }
    let unknown = Transaction::new(NamespaceId::from(3u32), vec![3]).commit();
    for (path, code) in [
        ("transaction/0/0".to_string(), 404),
        ("transaction/1/4".to_string(), 404),
        (format!("transaction/{BLOCKS}/0"), 404),
        (format!("transaction/hash/{unknown}"), 404),
        ("transaction/hash/nonsense".to_string(), 400),
    ] {
        assert_eq!(
            status(&base, &format!("v1/explorer/{path}")).await,
            code,
            "{path}"
        );
    }
}

/// The explorer summary is main's: the latest block, blocks and transactions, the counts, and the
/// histograms of the newest blocks, oldest first, each block's time from the block before it.
#[tokio::test]
async fn summarizes_the_chain_as_main() {
    let (store, blocks) = chain().await;
    let base = serve(&store).await;
    caught_up(&base, BLOCKS).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let read: Value = get(&client, "explorer/explorer-summary").await;
    let summary = &read["explorer_summary"];
    let total: u64 = blocks.iter().map(|block| block.num_transactions()).sum();
    let expected = json!({ "rollups": 0, "transactions": total, "blocks": BLOCKS });
    assert_eq!(summary["genesis_overview"], expected);
    assert_eq!(
        summary["latest_block"],
        json!(detail(blocks.last().unwrap()))
    );
    assert_eq!(
        summary["latest_blocks"],
        json!(summaries(&blocks, BLOCKS - 1, 10))
    );
    let latest = listed(&blocks, Target::Latest, 10, Filter::None);
    assert_eq!(summary["latest_transactions"], json!(latest));
    let histograms = &summary["histograms"];
    let heights: Vec<u64> = (0..BLOCKS).collect();
    assert_eq!(histograms["block_heights"], json!(heights));
    let mut times = vec![Value::Null];
    times.extend((1..BLOCKS).map(|_| json!(10.0)));
    assert_eq!(histograms["block_time"], json!(times));
    let counts: Vec<u64> = blocks
        .iter()
        .map(|block| block.num_transactions())
        .collect();
    assert_eq!(histograms["block_transactions"], json!(counts));
    let sizes: Vec<u64> = blocks.iter().map(|block| block.size()).collect();
    assert_eq!(histograms["block_size"], json!(sizes));
}

/// A search finds a block by its header's commitment, and the transactions of the newest blocks
/// that hold a transaction; nothing for what no block has.
#[tokio::test]
async fn searches_as_main() {
    let (store, blocks) = chain().await;
    let base = serve(&store).await;
    caught_up(&base, BLOCKS).await;
    let client = V1Client::new(base.join("v1/").unwrap());
    let found = |blocks: Value, transactions: Value| {
        let results = json!({ "blocks": blocks, "transactions": transactions });
        json!({ "search_results": results })
    };
    let block = &blocks[2];
    let path = format!("explorer/search/{}", block.hash());
    let expected = found(
        json!([BlockSummary::try_from(block.clone()).unwrap()]),
        json!([]),
    );
    assert_eq!(get::<Value>(&client, &path).await, expected, "{path}");

    let repeated = transaction(HIGH, 2, 0);
    let path = format!("explorer/search/{}", repeated.commit());
    let expected = [&blocks[4], &blocks[2]]
        .into_iter()
        .flat_map(|block| {
            let found = block.enumerate().enumerate();
            let found = found.filter(|(_, (_, tx))| tx.commit() == repeated.commit());
            found
                .map(|(offset, (_, tx))| TransactionSummary::try_from((block, offset, tx)).unwrap())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let expected = found(json!([]), json!(expected));
    assert_eq!(get::<Value>(&client, &path).await, expected, "{path}");

    let unknown = Transaction::new(NamespaceId::from(3u32), vec![3]).commit();
    for query in [
        unknown.to_string(),
        Commitment::<Header>::from_raw([7; 32]).to_string(),
    ] {
        let path = format!("explorer/search/{query}");
        let read: Value = get(&client, &path).await;
        assert_eq!(read, found(json!([]), json!([])), "{path}");
    }
    let leaf = TaggedBase64::new("LEAF", &[0; 32]).unwrap().to_string();
    for query in ["nonsense".to_string(), leaf] {
        let path = format!("v1/explorer/search/{query}");
        assert_eq!(status(&base, &path).await, 400, "{path}");
    }
}

/// What a transaction list starts from.
#[derive(Clone, Copy, Debug)]
enum Target {
    Latest,
    At(u64, u64),
    Hash(Commitment<Transaction>),
}

/// Which transactions a list holds.
#[derive(Clone, Copy, Debug)]
enum Filter {
    None,
    Block(u64),
    Namespace(u32),
}

/// A store of [`BLOCKS`] blocks, 10 seconds apart, and the blocks as main's explorer reads them.
///
/// Blocks 0 and 3 are empty. The others hold two transactions of [`HIGH`] and two of [`LOW`], and
/// block 4 also a copy of the first transaction of block 2. A payload holds its namespaces in the
/// order of their ids, whatever order they were sent in.
async fn chain() -> (LocalStore, Vec<BlockQueryData<SeqTypes>>) {
    let store = memory_store();
    let mut blocks = Vec::new();
    for height in 0..BLOCKS {
        let mut transactions = match height {
            0 | 3 => Vec::new(),
            _ => vec![
                transaction(HIGH, height, 0),
                transaction(HIGH, height, 1),
                transaction(LOW, height, 0),
                transaction(LOW, height, 1),
            ],
        };
        if height == 4 {
            transactions.push(transaction(HIGH, 2, 0));
        }
        let block = Block::new(height, 100 + 10 * height, &transactions).await;
        block.save(&store).await;
        let header = block.item.proposal.block_header().clone();
        blocks.push(BlockQueryData::new(header, block.payload.clone()));
    }
    (store, blocks)
}

/// The transaction `index` of `namespace` that [`chain`] puts at `height`.
fn transaction(namespace: u32, height: u64, index: u8) -> Transaction {
    Transaction::new(NamespaceId::from(namespace), vec![height as u8, index])
}

fn detail(block: &BlockQueryData<SeqTypes>) -> BlockDetail<SeqTypes> {
    BlockDetail::try_from(block.clone()).unwrap()
}

/// The summaries of the `limit` blocks at or before `from`, newest first.
fn summaries(blocks: &[BlockQueryData<SeqTypes>], from: u64, limit: usize) -> Vec<Value> {
    let until = blocks.len().min(from as usize + 1);
    let summaries = blocks[..until].iter().rev().take(limit);
    summaries
        .map(|block| json!(BlockSummary::try_from(block.clone()).unwrap()))
        .collect()
}

/// The detail of the transaction at `offset` of `block`, in payload order.
fn tx_detail(block: &BlockQueryData<SeqTypes>, offset: usize) -> Value {
    let (_, tx) = block.enumerate().nth(offset).unwrap();
    let detail = TransactionDetailResponse::try_from((block, offset, tx)).unwrap();
    assert_eq!(detail.details.size, detail.data[0].payload_size());
    json!(detail)
}

/// The summaries main's explorer lists for `target`, `limit` and `filter`.
///
/// It ranks the transactions by height, namespace and index in the namespace, takes the blocks
/// of the `limit + offset` ranked at or before the target, lists each block's in payload order
/// reversed, and skips the offset and, for a hash, what comes before it.
fn listed(
    blocks: &[BlockQueryData<SeqTypes>],
    target: Target,
    limit: usize,
    filter: Filter,
) -> Vec<Value> {
    let ranked = blocks.iter().flat_map(|block| {
        block.enumerate().map(move |(index, tx)| {
            let namespace = u64::from(tx.namespace());
            (
                (block.height(), namespace, index.position as u64),
                tx.commit(),
            )
        })
    });
    let mut ranked: Vec<_> = ranked.collect();
    ranked.sort_by_key(|(rank, _)| Reverse(*rank));
    let at = ranked.iter().find(|(rank, hash)| match target {
        Target::Latest => true,
        Target::At(height, _) => rank.0 == height,
        Target::Hash(target) => *hash == target,
    });
    let Some(&(at, _)) = at else {
        return Vec::new();
    };
    let offset = match target {
        Target::At(_, offset) => offset as usize,
        _ => 0,
    };
    let namespace = match filter {
        Filter::Namespace(namespace) => Some(u64::from(namespace)),
        _ => None,
    };
    let mut heights: Vec<u64> = match filter {
        Filter::Block(block) => vec![block],
        _ => ranked
            .iter()
            .filter(|(rank, _)| *rank <= at && namespace.is_none_or(|ns| rank.1 == ns))
            .take(limit + offset)
            .map(|(rank, _)| rank.0)
            .collect(),
    };
    heights.dedup();
    let summaries = heights.into_iter().flat_map(|height| {
        let block = &blocks[height as usize];
        let wanted = block.enumerate().map(|(_, tx)| tx);
        let wanted = wanted.filter(|tx| namespace.is_none_or(|ns| u64::from(tx.namespace()) == ns));
        let wanted: Vec<_> = wanted.collect();
        let summaries = wanted
            .into_iter()
            .enumerate()
            .map(|(index, tx)| TransactionSummary::try_from((block, index, tx)).unwrap());
        summaries.collect::<Vec<_>>().into_iter().rev()
    });
    summaries
        .skip(offset)
        .skip_while(|summary| matches!(target, Target::Hash(hash) if summary.hash != hash))
        .take(limit)
        .map(|summary| json!(summary))
        .collect()
}
