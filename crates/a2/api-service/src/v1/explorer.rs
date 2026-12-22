//! The v1 `explorer` routes, answered from the store's items, payload descriptions and
//! transaction index, without reading payloads but for a transaction's own bytes.
//!
//! A block counts once the store describes its payload, as main's explorer joins each header with
//! its payload. Transactions are ranked by height, namespace and index in the namespace, as main's
//! explorer ranks them, and listed in payload order reversed per block. A request reads at most
//! [`TRANSACTION_PLACES_LIMIT`] ranked transactions, where main's reads as many as its offset
//! asks.

use std::collections::VecDeque;

use anyhow::Context;
use committable::{Commitment, Committable};
use espresso_api::{
    error::AvailabilityError,
    v1::{BlockIdent, ExplorerApi, TxIdent, TxSummaryFilter},
};
use espresso_types::{Header, NamespaceId, SeqTypes, Transaction};
use hotshot_query_service_types::explorer::{
    BlockDetail, BlockSummary, ExplorerHistograms, ExplorerSummary, GenesisOverview, SearchResult,
    Timestamp, TransactionDetail, TransactionSummary,
    response::{
        BlockDetailResponse, BlockSummaryResponse, ExplorerSummaryResponse, SearchResultResponse,
        TransactionDetailResponse, TransactionSummariesResponse,
    },
    traits::{ExplorerHeader, ExplorerTransaction},
};
use hotshot_types::{data::BlockNumber, traits::block_contents::BlockHeader};
use store_api::{
    Lookup, PayloadInfo, RANGE_LIMIT, TRANSACTION_PLACES_LIMIT, TransactionPlace, TransactionRank,
};
use tagged_base64::{Tagged, TaggedBase64};

use super::{V1, error};
use crate::reader::Wait;

/// The most blocks or transactions one request lists, as in main's API.
const LIMIT: u64 = 100;

/// How many blocks and transactions the explorer summary lists, as in main's API.
const SUMMARY_ROWS: u64 = 10;

/// How many of the newest blocks the explorer summary's histograms cover, as in main's API.
const HISTOGRAM_BLOCKS: u64 = 50;

/// How many blocks holding a transaction a search lists, as in main's API.
const SEARCH_BLOCKS: usize = 5;

#[tonic::async_trait]
impl ExplorerApi for V1 {
    /// The detail of the block `ident` names; for the latest, of the newest described block.
    async fn get_block_detail(
        &self,
        ident: BlockIdent,
    ) -> anyhow::Result<BlockDetailResponse<SeqTypes>> {
        let latest = matches!(ident, BlockIdent::Latest);
        let height = self.block_height(ident).await?;
        let described = match latest {
            true => self.described_before(height, 1).await?.pop(),
            false => self.described(height).await?,
        };
        let (header, info) = described.ok_or_else(|| not_found(format!("no block {height}")))?;
        Ok(block_detail(&header, &info)?.into())
    }

    /// The summaries of the described blocks at or before the target, newest first.
    ///
    /// A height past `i64::MAX` lists none, as main's query selects no rows for it.
    async fn get_block_summaries(
        &self,
        target: BlockIdent,
        limit: u64,
    ) -> anyhow::Result<BlockSummaryResponse<SeqTypes>> {
        let limit = checked_limit(limit)?;
        if matches!(target, BlockIdent::Height(height) if height > i64::MAX as u64) {
            return Ok(Vec::new().into());
        }
        let height = self.block_height(target).await?;
        let described = self.described_before(height, limit).await?;
        let summaries = described
            .iter()
            .map(|(header, info)| block_summary(header, info))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(summaries.into())
    }

    async fn get_transaction_detail(
        &self,
        ident: TxIdent,
    ) -> anyhow::Result<TransactionDetailResponse<SeqTypes>> {
        let place = self.detailed_place(ident).await?;
        let height = place.height.u64();
        let described = self.described(height).await?;
        let (_, info) = described.ok_or_else(|| not_found(format!("no block {height}")))?;
        let read = self.0.reader.transaction_of(&place, Wait::Briefly).await;
        let (header, transaction) = read.map_err(error)?;
        let details = TransactionDetail {
            hash: transaction.commit(),
            height,
            block_confirmed: true,
            offset: place.position,
            num_transactions: info.num_transactions,
            size: transaction.payload_size(),
            time: timestamp(&header)?,
            sequencing_fees: Vec::new(),
            fee_details: Vec::new(),
        };
        let detail = hotshot_query_service_types::explorer::TransactionDetailResponse {
            details,
            data: vec![transaction],
        };
        Ok(detail.into())
    }

    /// The transactions of the blocks that hold the `limit + offset` transactions ranked at or
    /// before the target, each block's in payload order reversed, from the offset on.
    ///
    /// A hash target also skips the transactions listed before it. A target that names no
    /// transaction lists none.
    async fn get_transaction_summaries(
        &self,
        target: TxIdent,
        limit: u64,
        filter: TxSummaryFilter,
    ) -> anyhow::Result<TransactionSummariesResponse<SeqTypes>> {
        let limit = checked_limit(limit)?;
        let offset = match &target {
            TxIdent::HeightAndOffset(_, offset) => *offset,
            _ => 0,
        };
        if limit
            .checked_add(offset)
            .is_none_or(|n| n > i64::MAX as u64)
        {
            return Err(bad_request(format!("offset {offset} is too large")));
        }
        let hash = match &target {
            TxIdent::Hash(hash) => Some(parse_transaction_hash(hash)?),
            _ => None,
        };
        let Some(at) = self.target_rank(&target, hash).await? else {
            return Ok(Vec::new().into());
        };
        let listed = match filter {
            TxSummaryFilter::Block(block) => {
                let mut listed = self.listing(block, None).await?;
                listed.reverse();
                listed
            },
            TxSummaryFilter::None => self.listings_before(at, None, limit + offset).await?,
            TxSummaryFilter::Namespace(namespace) => {
                let namespace = Some(namespace.into());
                self.listings_before(at, namespace, limit + offset).await?
            },
        };
        let summaries = listed
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .skip_while(|summary| hash.is_some_and(|hash| summary.hash != hash))
            .take(limit as usize)
            .collect::<Vec<_>>();
        Ok(summaries.into())
    }

    /// The newest block and blocks, the newest transactions, the histograms of the newest blocks,
    /// and the counts of blocks and of transactions.
    ///
    /// `blocks` is the height after the newest, as in main's API, not how many blocks the store
    /// keeps.
    async fn get_explorer_summary(&self) -> anyhow::Result<ExplorerSummaryResponse<SeqTypes>> {
        let latest_block = self
            .get_block_detail(BlockIdent::Latest)
            .await?
            .block_detail;
        let newest = self.block_height(BlockIdent::Latest).await?;
        let latest_blocks = self.get_block_summaries(BlockIdent::Latest, SUMMARY_ROWS);
        let latest_blocks = latest_blocks.await?.block_summaries;
        let filter = TxSummaryFilter::None;
        let latest = self.get_transaction_summaries(TxIdent::Latest, SUMMARY_ROWS, filter);
        let latest_transactions = latest.await?.transaction_summaries;
        let floor = self.0.reader.bounds().await.map_err(error)?.floor;
        let heights = floor..=BlockNumber::new(newest.max(floor.u64()));
        let totals = self.0.reader.store().totals(heights, None).await?;
        let summary = ExplorerSummary {
            latest_block,
            genesis_overview: GenesisOverview {
                rollups: 0,
                transactions: totals.totals.transactions,
                blocks: newest + 1,
            },
            latest_blocks,
            latest_transactions,
            histograms: self.histograms(newest).await?,
        };
        Ok(summary.into())
    }

    /// The block whose header has the commitment `query`, or the transactions of the newest
    /// blocks that hold the transaction `query`; nothing for a commitment no stored block has.
    async fn get_search_result(
        &self,
        query: String,
    ) -> anyhow::Result<SearchResultResponse<SeqTypes>> {
        let parsed: TaggedBase64 = query
            .parse()
            .map_err(|err| bad_request(format!("invalid search query {query}: {err}")))?;
        let mut found = SearchResult {
            blocks: Vec::new(),
            transactions: Vec::new(),
        };
        if parsed.tag() == Commitment::<Header>::tag() {
            let store = self.0.reader.store();
            if let Ok(commitment) = query.parse::<Commitment<Header>>()
                && let Some(height) = store.height_of(&Lookup::Header(commitment)).await?
                && let Some((header, info)) = self.described(height.u64()).await?
            {
                found.blocks.push(block_summary(&header, &info)?);
            }
        } else if parsed.tag() == Commitment::<Transaction>::tag() {
            if let Ok(hash) = query.parse::<Commitment<Transaction>>() {
                let places = self
                    .0
                    .reader
                    .store()
                    .transactions_with_hash(&hash, SEARCH_BLOCKS);
                for place in places.await? {
                    let listed = self.listing(place.height.u64(), None).await?;
                    let matching = listed.into_iter().filter(|summary| summary.hash == hash);
                    found.transactions.extend(matching);
                }
            }
        } else {
            return Err(bad_request(format!(
                "unsupported search query {query}: expected a BLOCK~ or TX~ hash"
            )));
        }
        Ok(found.into())
    }
}

impl V1 {
    /// The height of the block `ident` names; the newest for the latest.
    async fn block_height(&self, ident: BlockIdent) -> anyhow::Result<u64> {
        match ident {
            BlockIdent::Height(height) => Ok(height),
            BlockIdent::Latest => {
                let newest = self.0.reader.newest().await.map_err(error)?;
                newest.ok_or_else(|| not_found("no blocks are stored yet"))
            },
            BlockIdent::Hash(hash) => {
                let commitment: Commitment<Header> = hash
                    .parse()
                    .map_err(|err| bad_request(format!("invalid block hash {hash}: {err}")))?;
                let lookup = Lookup::Header(commitment);
                let height = self.0.reader.store().height_of(&lookup).await?;
                let height = height.ok_or_else(|| not_found(format!("no block {hash}")))?;
                Ok(height.u64())
            },
        }
    }

    /// The header of the block at `height` and the description of its payload, if the store
    /// keeps both.
    async fn described(&self, height: u64) -> anyhow::Result<Option<(Header, PayloadInfo)>> {
        let described = self.described_in(height..height.saturating_add(1)).await?;
        Ok(described.into_iter().next())
    }

    /// The headers and payload descriptions of the newest `count` blocks at or before `height`
    /// the store keeps both of, newest first.
    ///
    /// It reads from the newest stored height down, `count` heights first and twice as many each
    /// time after, up to [`RANGE_LIMIT`], so that a run of heights without payload descriptions
    /// costs few reads.
    async fn described_before(
        &self,
        height: u64,
        count: u64,
    ) -> anyhow::Result<Vec<(Header, PayloadInfo)>> {
        let bounds = self.0.reader.bounds().await.map_err(error)?;
        let floor = bounds.floor.u64();
        let Some(newest) = bounds.newest else {
            return Ok(Vec::new());
        };
        let mut found = Vec::new();
        let mut until = height.min(newest.u64()).saturating_add(1);
        let mut window = count;
        while (found.len() as u64) < count && until > floor {
            let from = until.saturating_sub(window).max(floor);
            found.extend(self.described_in(from..until).await?.into_iter().rev());
            until = from;
            window = window.saturating_mul(2).min(RANGE_LIMIT);
        }
        found.truncate(count as usize);
        Ok(found)
    }

    /// The headers and payload descriptions of the blocks in `heights` the store keeps both of,
    /// in height order.
    async fn described_in(
        &self,
        heights: std::ops::Range<u64>,
    ) -> anyhow::Result<Vec<(Header, PayloadInfo)>> {
        let mut described = Vec::new();
        let mut from = heights.start;
        while from < heights.end {
            let range = BlockNumber::new(from)..BlockNumber::new(heights.end);
            let records = self.0.reader.store().records(range).await?;
            if records.is_empty() {
                break;
            }
            for record in records {
                let header = record.item()?.proposal.block_header().clone();
                from = header.height() + 1;
                if let Some(info) = record.parts()?.payload_info {
                    described.push((header, info));
                }
            }
        }
        Ok(described)
    }

    /// The rank of the transaction a summaries `target` names: the newest transaction, the last
    /// of a height, or the newest copy of the transaction `hash`; `None` if there is none.
    async fn target_rank(
        &self,
        target: &TxIdent,
        hash: Option<Commitment<Transaction>>,
    ) -> anyhow::Result<Option<TransactionRank>> {
        let store = self.0.reader.store();
        let place = match (target, hash) {
            (TxIdent::Latest, _) => store.transactions_before(None, None, 1).await?,
            (TxIdent::HeightAndOffset(height, _), _) => {
                let at = TransactionRank {
                    height: BlockNumber::new(*height),
                    namespace: NamespaceId(u64::MAX),
                    index_in_namespace: u64::MAX,
                };
                let places = store.transactions_before(Some(at), None, 1).await?;
                places
                    .into_iter()
                    .filter(|place| place.height.u64() == *height)
                    .collect()
            },
            (TxIdent::Hash(_), Some(hash)) => store.transactions_with_hash(&hash, 1).await?,
            (TxIdent::Hash(_), None) => Vec::new(),
        };
        Ok(place.first().map(TransactionRank::of))
    }

    /// The transactions of the blocks that hold the first `count` transactions ranked at or
    /// before `at`, of `namespace` only if given, each block's in payload order reversed.
    ///
    /// It reads at most [`TRANSACTION_PLACES_LIMIT`] ranked transactions.
    async fn listings_before(
        &self,
        at: TransactionRank,
        namespace: Option<NamespaceId>,
        count: u64,
    ) -> anyhow::Result<Vec<TransactionSummary<SeqTypes>>> {
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        let ranked = self
            .0
            .reader
            .store()
            .transactions_before(Some(at), namespace, count);
        let mut heights: Vec<u64> = ranked.await?.iter().map(|p| p.height.u64()).collect();
        heights.dedup();
        let mut listed = Vec::new();
        for height in heights {
            let mut block = self.listing(height, namespace).await?;
            block.reverse();
            listed.extend(block);
        }
        Ok(listed)
    }

    /// The summaries of the transactions of the block at `height`, of `namespace` only if given,
    /// in payload order, each with its index among them; none if the store does not describe the
    /// block's payload.
    async fn listing(
        &self,
        height: u64,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<Vec<TransactionSummary<SeqTypes>>> {
        let Some((header, info)) = self.described(height).await? else {
            return Ok(Vec::new());
        };
        let time = timestamp(&header)?;
        let places = self.places(height, namespace).await?;
        let summaries = places
            .into_iter()
            .enumerate()
            .map(|(index, place)| TransactionSummary {
                hash: place.hash,
                rollups: vec![place.location.namespace],
                height,
                offset: index as u64,
                num_transactions: info.num_transactions,
                time,
            });
        Ok(summaries.collect())
    }

    /// The places of the transactions of the block at `height`, of `namespace` only if given, in
    /// payload order.
    async fn places(
        &self,
        height: u64,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let height = BlockNumber::new(height);
        let mut places: Vec<TransactionPlace> = Vec::new();
        loop {
            let from = places.last().map_or(0, |place| place.position + 1);
            let store = self.0.reader.store();
            let page = store.transaction_places(height, namespace, from, TRANSACTION_PLACES_LIMIT);
            let page = page.await?;
            let full = page.len() == TRANSACTION_PLACES_LIMIT;
            places.extend(page);
            if !full {
                return Ok(places);
            }
        }
    }

    /// The place of the transaction `ident` names for its detail: the last in payload order of
    /// the newest block with transactions, the one at a position of a height, or the first copy
    /// of a hash in the newest block that holds it.
    async fn detailed_place(&self, ident: TxIdent) -> anyhow::Result<TransactionPlace> {
        let store = self.0.reader.store();
        let place = match ident {
            TxIdent::Latest => {
                let newest = store.transactions_before(None, None, 1).await?;
                match newest.first() {
                    Some(newest) => self.places(newest.height.u64(), None).await?.pop(),
                    None => None,
                }
            },
            TxIdent::HeightAndOffset(height, offset) => {
                store
                    .transaction_at(BlockNumber::new(height), offset)
                    .await?
            },
            TxIdent::Hash(hash) => {
                let hash = parse_transaction_hash(&hash)?;
                let copies = store
                    .transactions_with_hash(&hash, TRANSACTION_PLACES_LIMIT)
                    .await?;
                let newest = copies.first().map(|place| place.height);
                let in_newest = copies
                    .into_iter()
                    .filter(|place| Some(place.height) == newest);
                in_newest.min_by_key(|place| place.position)
            },
        };
        place.ok_or_else(|| not_found("no such transaction"))
    }

    /// The histograms of the described blocks among the [`HISTOGRAM_BLOCKS`] up to `newest`,
    /// oldest first.
    ///
    /// A block's time is its timestamp less that of the described block before it, which is read
    /// for the oldest too, as main's API reads one block more.
    async fn histograms(&self, newest: u64) -> anyhow::Result<ExplorerHistograms> {
        let from = newest.saturating_sub(HISTOGRAM_BLOCKS);
        let described = self.described_in(from..newest + 1).await?;
        let mut histograms = ExplorerHistograms {
            block_time: VecDeque::new(),
            block_size: VecDeque::new(),
            block_transactions: VecDeque::new(),
            block_heights: VecDeque::new(),
        };
        let mut before: Option<u64> = None;
        for (header, info) in &described {
            let millis = header.timestamp_millis();
            let time = before.map(|before| (millis as i64 - before as i64) as f64 / 1000.0);
            before = Some(millis);
            histograms.block_time.push_back(time);
            histograms.block_size.push_back(Some(info.size));
            histograms
                .block_transactions
                .push_back(info.num_transactions);
            histograms.block_heights.push_back(header.height());
        }
        while histograms.block_heights.len() > HISTOGRAM_BLOCKS as usize {
            histograms.block_time.pop_front();
            histograms.block_size.pop_front();
            histograms.block_transactions.pop_front();
            histograms.block_heights.pop_front();
        }
        Ok(histograms)
    }
}

/// The detail of the block of `header` whose payload `info` describes.
fn block_detail(header: &Header, info: &PayloadInfo) -> anyhow::Result<BlockDetail<SeqTypes>> {
    Ok(BlockDetail {
        hash: header.commit(),
        height: header.height(),
        time: timestamp(header)?,
        num_transactions: info.num_transactions,
        proposer_id: header.proposer_id(),
        fee_recipient: header.fee_info_account(),
        size: info.size,
        block_reward: vec![header.fee_info_balance().into()],
    })
}

/// The summary of the block of `header` whose payload `info` describes.
fn block_summary(header: &Header, info: &PayloadInfo) -> anyhow::Result<BlockSummary<SeqTypes>> {
    Ok(BlockSummary {
        hash: header.commit(),
        height: header.height(),
        proposer_id: header.proposer_id(),
        num_transactions: info.num_transactions,
        size: info.size,
        time: timestamp(header)?,
    })
}

/// The time of `header`, to the millisecond.
fn timestamp(header: &Header) -> anyhow::Result<Timestamp> {
    let nanos = i128::from(header.timestamp_millis()) * 1_000_000;
    let time = time::OffsetDateTime::from_unix_timestamp_nanos(nanos);
    Ok(Timestamp(
        time.context("a header's timestamp out of range")?,
    ))
}

/// `limit` if it is from 1 to [`LIMIT`], as main's API requires.
fn checked_limit(limit: u64) -> anyhow::Result<u64> {
    match limit {
        0 => Err(bad_request("limit must be greater than 0")),
        limit if limit > LIMIT => Err(bad_request(format!("limit must be <= {LIMIT}"))),
        limit => Ok(limit),
    }
}

fn parse_transaction_hash(hash: &str) -> anyhow::Result<Commitment<Transaction>> {
    hash.parse()
        .map_err(|err| bad_request(format!("invalid tx hash {hash}: {err}")))
}

fn not_found(message: impl Into<String>) -> anyhow::Error {
    AvailabilityError::NotFound(message.into()).into()
}

fn bad_request(message: impl Into<String>) -> anyhow::Error {
    AvailabilityError::BadRequest(message.into()).into()
}
