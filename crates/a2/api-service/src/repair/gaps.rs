//! Filling the heights, payloads and VID common data the store lacks.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    convert::Infallible,
    ops::Range,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, anyhow, bail, ensure};
use bytes::{Bytes, BytesMut};
use chain_api::{
    ChainClient,
    proto::GetRecordsRequest,
    records::{RECORD_RANGE_LIMIT, from_proto},
};
use committable::Committable;
use consensus_api::FINALITY_VIEWS;
use espresso_api::payload_data;
use espresso_types::{Header, Payload};
use futures::{FutureExt, StreamExt};
use hotshot_types::{
    data::{BlockNumber, EpochNumber, VidCommitment, VidCommon, ns_table::parse_ns_table},
    traits::{
        EncodeBytes,
        block_contents::{BlockHeader, BlockPayload},
    },
    vid::{
        advz::{ADVZScheme, advz_scheme},
        avidm::{AvidMScheme, init_avidm_param},
        avidm_gf2::{AvidmGf2Scheme, init_avidm_gf2_param},
    },
};
use jf_advz::VidScheme;
use reqwest::StatusCode;
use store_api::{
    Item, Missing, Order::NewestFirst, Part, Parts, Record, Store, wire::MAX_MESSAGE_SIZE,
};
use tokio::{
    task::spawn_blocking,
    time::{Instant, sleep, sleep_until, timeout},
};
use tonic::transport::{ClientTlsConfig, Endpoint};
use url::Url;

use crate::repair::{
    certs::Checker,
    peers::{Peer, Peers},
};

/// The least time between two passes.
const PASS_INTERVAL: Duration = Duration::from_secs(1);

/// How long to wait before following the store's changes again after they ended or failed.
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);

/// How many gaps of heights one pass fills at most.
const GAPS_PER_PASS: usize = 16;

/// How many heights one pass fills the payload or VID common data of at most.
const PARTS_PER_PASS: usize = 4 * RECORD_RANGE_LIMIT as usize;

/// How many ranges of heights one read of what the store lacks returns at most.
const MISSING_PAGE: usize = 256;

/// How long a peer may take to connect, to answer a request, and between two messages it sends.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a connection to another service is pinged, and how long a ping may go unanswered
/// before the connection is dropped.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// The largest payload taken from a peer, above the 100 MiB blocks are sized for.
const MAX_PAYLOAD_SIZE: usize = 256 << 20;

/// How long a peer may take to send the records of one request, at most
/// [`RECORD_RANGE_LIMIT`] of them, which hold no payloads.
const RECORDS_DEADLINE: Duration = Duration::from_secs(120);

/// How long a peer may take to send a payload: [`MAX_PAYLOAD_SIZE`] at 1 MiB/s.
const PAYLOAD_DEADLINE: Duration = Duration::from_secs(256);

/// How long something no peer could give waits before it is tried again; the wait doubles with
/// each failure, up to [`MAX_RETRY_DELAY`].
const RETRY_DELAY: Duration = Duration::from_secs(2);

const MAX_RETRY_DELAY: Duration = Duration::from_secs(600);

/// The largest number of storage nodes or total weight of VID common data taken from a peer,
/// far above any stake table's, so that a peer cannot make checking a payload take long.
const MAX_VID_WEIGHT: usize = 1 << 14;

/// How long the lease on a gap or an epoch lasts: long enough to fill it, mostly. One that takes
/// longer may be filled twice, which does no harm.
const WORK_LEASE: Duration = Duration::from_secs(300);

/// Fills the gaps of the store's final chain from its peers.
pub struct GapFiller {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) peers: Arc<Peers>,

    /// How many blocks an epoch has.
    pub(crate) epoch_height: u64,

    /// How many heights behind the newest a height is final: [`FINALITY_VIEWS`], since each
    /// height takes a view at least, so a height that many behind is that many views behind.
    /// Consensus may still send a height that is not final, so it is left to consensus.
    pub(crate) finality: u64,

    /// For payloads the store answers with where they are.
    http: reqwest::Client,

    /// The gaps of heights no peer filled, by their first height.
    pub(crate) item_retries: Retries,

    /// The runs of heights whose payload or VID common data no peer had.
    pub(crate) part_retries: Retries,

    /// Who this filler is among the API services repairing the store, if it shares the work with
    /// them through leases.
    holder: Option<String>,
}

impl GapFiller {
    /// A filler of `store` from `peers`, for a chain whose epochs have `epoch_height` blocks.
    pub fn new(store: Arc<dyn Store>, peers: Arc<Peers>, epoch_height: u64) -> Self {
        Self {
            store,
            peers,
            epoch_height,
            finality: FINALITY_VIEWS,
            http: crate::payload::client(),
            item_retries: Retries::default(),
            part_retries: Retries::default(),
            holder: None,
        }
    }

    /// Shares the work with the other API services repairing the store: from now on this filler
    /// works on a gap only while it holds its lease, as `holder`.
    pub fn with_leases(mut self, holder: String) -> Self {
        self.holder = Some(holder);
        self
    }

    /// Fills gaps whenever the store changes, and when something is due to be tried again, at
    /// most once per [`PASS_INTERVAL`], for good.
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
            let started = Instant::now();
            self.pass().await;
            sleep(PASS_INTERVAL.saturating_sub(started.elapsed())).await;
            // The changes that came during the pass are one change.
            let mut changed = false;
            while let Some(change) = changes.next().now_or_never() {
                match change {
                    Some(()) => changed = true,
                    None => return Ok(()),
                }
            }
            if changed {
                continue;
            }
            let retry = self
                .next_retry()
                .unwrap_or_else(|| Instant::now() + MAX_RETRY_DELAY);
            tokio::select! {
                change = changes.next() => if change.is_none() {
                    return Ok(());
                },
                () = sleep_until(retry) => {},
            }
        }
    }

    /// Fills the gaps of each kind, each from the first peer that has it. A step that fails does
    /// not stop the other.
    ///
    /// What was due when the pass started and is not waiting again after it was either done or
    /// left to another service, so it is forgotten.
    pub(crate) async fn pass(&mut self) {
        let started = Instant::now();
        self.fill().await;
        self.item_retries.forget_due(started);
        self.part_retries.forget_due(started);
    }

    async fn fill(&mut self) {
        let bounds = match self.store.bounds().await {
            Ok(bounds) => bounds,
            Err(err) => {
                tracing::warn!("reading the store's bounds failed: {err:#}");
                return;
            },
        };
        let Some(newest) = bounds.newest else {
            return;
        };
        let (floor, newest) = (*bounds.floor, *newest);
        self.peers.refresh(self.epoch_of(newest)).await;
        if self.peers.shuffled().is_empty() {
            tracing::debug!("no API service to repair the store from");
            return;
        }
        // The heights before it are final.
        let Some(final_until) = (newest + 1).checked_sub(self.finality) else {
            return;
        };
        self.item_retries.forget_before(floor);
        self.part_retries.forget_before(floor);
        if let Err(err) = self.fill_items(floor, newest, final_until).await {
            tracing::warn!("filling gaps failed: {err:#}");
        }
        if let Err(err) = self.fill_parts(floor, final_until).await {
            tracing::warn!("filling payloads failed: {err:#}");
        }
    }

    /// Whether this filler may work on what the lease `name` names: always, without leases, and
    /// otherwise while it holds the lease.
    async fn may_work(&self, name: &str) -> anyhow::Result<bool> {
        match &self.holder {
            None => Ok(true),
            Some(holder) => self.store.lease(name, holder, WORK_LEASE).await,
        }
    }

    /// The epoch of the block at `height`.
    fn epoch_of(&self, height: u64) -> u64 {
        hotshot_types::utils::epoch_from_block_number(height, self.epoch_height)
    }

    /// Up to `limit` ranges of the heights in `within` that miss `what`, the newest first, but for
    /// those `skip` leaves out.
    async fn missing(
        &self,
        what: Missing,
        within: Range<u64>,
        limit: usize,
        skip: impl Fn(&Range<u64>) -> bool,
    ) -> anyhow::Result<Vec<Range<u64>>> {
        let mut found = Vec::new();
        let mut until = within.end;
        while found.len() < limit && within.start < until {
            let page = self
                .store
                .missing(
                    what,
                    block(within.start)..block(until),
                    MISSING_PAGE,
                    NewestFirst,
                )
                .await?;
            let Some(last) = page.last() else {
                break;
            };
            until = *last.start;
            let full = page.len() == MISSING_PAGE;
            found.extend(
                page.into_iter()
                    .map(|range| *range.start..*range.end)
                    .filter(|range| !skip(range)),
            );
            if !full {
                break;
            }
        }
        found.truncate(limit);
        Ok(found)
    }

    /// Fills the final gaps of heights, the newest first.
    ///
    /// A gap is filled from the top down, from the stored height after it, so a gap counts as
    /// final only if that height is final too.
    async fn fill_items(
        &mut self,
        floor: u64,
        newest: u64,
        final_until: u64,
    ) -> anyhow::Result<()> {
        let gaps = self
            .missing(Missing::Item, floor..newest + 1, GAPS_PER_PASS, |gap| {
                gap.end >= final_until || self.item_retries.waiting_at(gap.start).is_some()
            })
            .await?;
        for gap in gaps {
            let lease = format!("repair/items/{}", gap.start);
            // Another service fills it; looked at again in the next pass.
            if !self.may_work(&lease).await? {
                continue;
            }
            match self.fill_gap(gap.clone(), &lease).await {
                Ok(()) => self.item_retries.succeeded(gap.clone()),
                Err(err) => {
                    tracing::warn!(?gap, "filling a gap failed: {err:#}");
                    self.item_retries.failed(gap.clone());
                },
            }
        }
        Ok(())
    }

    /// Fills `gap` from the top down, from the first peer that continues the chain, renewing
    /// `lease` before each request, and leaving the rest once another service holds it.
    async fn fill_gap(&self, gap: Range<u64>, lease: &str) -> anyhow::Result<()> {
        let mut child = self
            .store
            .item(block(gap.end))
            .await?
            .context("the height after a gap is stored")?;
        let mut end = gap.end;
        while end > gap.start {
            if end < gap.end && !self.may_work(lease).await? {
                tracing::debug!(?gap, end, "another service took the gap over");
                return Ok(());
            }
            let start = gap.start.max(end.saturating_sub(RECORD_RANGE_LIMIT));
            let mut filled = false;
            for peer in self.peers.shuffled() {
                match self.fill_items_from(&peer, start..end, &child).await {
                    Ok(Some((new_end, new_child))) => {
                        (end, child, filled) = (new_end, new_child, true);
                        break;
                    },
                    Ok(None) => {},
                    Err(err) => tracing::debug!(%peer, "{err:#}"),
                }
            }
            if !filled {
                bail!("no peer has heights {start}..{end}");
            }
        }
        Ok(())
    }

    /// Stores the heights of `heights` that `peer` has and that continue the chain down from
    /// `child`, the item at `heights.end`, with the certificates the peer sends that check.
    /// Returns the lowest height stored and its item, if any.
    ///
    /// A certificate that fails its check shows the peer faulty, so it stops the fill there.
    async fn fill_items_from(
        &self,
        peer: &Peer,
        heights: Range<u64>,
        child: &Item,
    ) -> anyhow::Result<Option<(u64, Item)>> {
        let records = fetch(peer, heights.clone(), true).await?;
        let mut checkers = BTreeMap::new();
        let mut stored = None;
        let mut child = child.clone();
        for record in records.iter().rev() {
            if *record.height + 1 != child.proposal.height() {
                break;
            }
            let item = checked_item(record, &child)?;
            let height = item.proposal.height();
            let mut parts = self.checked_certs(&mut checkers, &item, record).await?;
            // The genesis block has no certificates.
            parts.certs_known = height == 0;
            self.store.save_block(&item, &parts).await?;
            stored = Some((height, item.clone()));
            child = item;
        }
        Ok(stored)
    }

    /// The certificates `record` holds for `item`, if they check against the stake table the
    /// store holds for their epoch, and none without that stake table. `checkers` keeps a checker
    /// per epoch, so that each stake table is read once.
    async fn checked_certs(
        &self,
        checkers: &mut BTreeMap<u64, Option<Checker>>,
        item: &Item,
        record: &Record,
    ) -> anyhow::Result<Parts> {
        let parts = record.parts()?;
        if parts.cert2.is_none() && parts.state_cert.is_none() {
            return Ok(Parts::default());
        }
        let epoch = self.epoch_of(item.proposal.height());
        let checker = match checkers.entry(epoch) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let table = self.store.stake_table(EpochNumber::new(epoch)).await?;
                entry.insert(table.map(|table| Checker::new(epoch, table, self.epoch_height)))
            },
        };
        match checker {
            Some(checker) => checker.check(item, parts).await,
            None => Ok(Parts::default()),
        }
    }

    /// Fills the payloads and VID common data of final heights, the newest first.
    async fn fill_parts(&mut self, floor: u64, final_until: u64) -> anyhow::Result<()> {
        let mut heights = BTreeSet::new();
        for part in [Part::VidCommon, Part::PayloadStored] {
            let ranges = self
                .missing(
                    Missing::Part(part),
                    floor..final_until,
                    PARTS_PER_PASS,
                    |_| false,
                )
                .await?;
            for range in ranges {
                let mut end = range.end;
                while end > range.start && heights.len() < PARTS_PER_PASS {
                    // A height of a run that failed skips the rest of the run.
                    match self.part_retries.waiting_at(end - 1) {
                        Some(start) => end = start.max(range.start),
                        None => {
                            heights.insert(end - 1);
                            end -= 1;
                        },
                    }
                }
            }
        }
        let heights: BTreeSet<u64> = heights.into_iter().rev().take(PARTS_PER_PASS).collect();
        for run in runs(&heights).into_iter().rev() {
            let lease = format!("repair/parts/{}", run.start);
            for peer in self.peers.shuffled() {
                match self.fill_parts_from(&peer, run.clone(), &lease).await {
                    // Another service fills it; looked at again in the next pass.
                    Ok(false) => break,
                    Ok(true) => {},
                    Err(err) => tracing::debug!(%peer, ?run, "{err:#}"),
                }
                if self.lacking(run.clone()).await?.is_empty() {
                    break;
                }
            }
            match self.lacking(run.clone()).await?.is_empty() {
                true => self.part_retries.succeeded(run.clone()),
                false if self.may_work(&lease).await? => self.part_retries.failed(run.clone()),
                false => {},
            }
        }
        Ok(())
    }

    /// Fills what the heights of `run` lack of their payloads and VID common data from `peer`,
    /// renewing `lease` before each height. False once another service holds the lease.
    ///
    /// A height the peer fails, by a payload that is slow or does not check, ends the peer's
    /// turn, so that one peer cannot hold the run up height by height.
    async fn fill_parts_from(
        &self,
        peer: &Peer,
        run: Range<u64>,
        lease: &str,
    ) -> anyhow::Result<bool> {
        if !self.may_work(lease).await? {
            return Ok(false);
        }
        let mut offered = BTreeMap::new();
        for record in fetch(peer, run.clone(), false).await? {
            if let Some(common) = record.parts()?.vid_common {
                offered.insert(*record.height, common);
            }
        }
        for height in run {
            if !self.may_work(lease).await? {
                return Ok(false);
            }
            self.fill_height(peer, height, offered.remove(&height))
                .await
                .with_context(|| format!("height {height}"))?;
        }
        Ok(true)
    }

    /// Fills what `height` lacks of its payload and VID common data, from what the store holds,
    /// `offered`, and the payload `peer` has.
    async fn fill_height(
        &self,
        peer: &Peer,
        height: u64,
        offered: Option<VidCommon>,
    ) -> anyhow::Result<()> {
        let Some(item) = self.store.item(block(height)).await? else {
            return Ok(());
        };
        let header = item.proposal.block_header().clone();
        let commitment = header.payload_commitment();
        let stored = self.store.vid_common(block(height)).await?;
        let held = self.store.payload_status(&commitment).await?.held;
        if stored.is_some() && held {
            return Ok(());
        }
        // Without VID common data the payload cannot be checked; another peer may have it.
        let Some(common) = stored.clone().or(offered) else {
            return Ok(());
        };
        let payload = match held {
            true => crate::payload::read(&*self.store, &self.http, &commitment, None)
                .await?
                .context("the store lost the payload")?,
            false => match fetch_payload(&self.http, peer, &commitment).await? {
                Some(payload) => payload,
                // Another peer may have it.
                None => return Ok(()),
            },
        };
        let (payload, common) = checked_parts(header.clone(), payload, common).await?;
        if stored.is_none() {
            let parts = Parts {
                vid_common: Some(common),
                ..Default::default()
            };
            self.store.save_parts(block(height), &parts).await?;
        }
        if !held {
            self.store
                .save_payload(&commitment, header.ns_table(), payload)
                .await?;
        }
        Ok(())
    }

    /// The heights of `run` that lack a payload or VID common data.
    async fn lacking(&self, run: Range<u64>) -> anyhow::Result<BTreeSet<u64>> {
        let mut lacking = BTreeSet::new();
        for part in [Part::VidCommon, Part::PayloadStored] {
            let limit = (run.end - run.start) as usize;
            let ranges = self
                .missing(Missing::Part(part), run.clone(), limit, |_| false)
                .await?;
            lacking.extend(ranges.into_iter().flatten());
        }
        Ok(lacking)
    }

    fn next_retry(&self) -> Option<Instant> {
        [self.item_retries.next(), self.part_retries.next()]
            .into_iter()
            .flatten()
            .min()
    }
}

/// Runs of heights to try again, by their first, each with its end, when it is due and how long
/// it waited last. The runs never overlap.
#[derive(Debug, Default)]
pub(crate) struct Retries(BTreeMap<u64, (u64, Instant, Duration)>);

impl Retries {
    /// The start of the run with `height` that failed and is not due yet, if there is one.
    pub(crate) fn waiting_at(&self, height: u64) -> Option<u64> {
        let (start, (end, at, _)) = self.0.range(..=height).next_back()?;
        (height < *end && *at > Instant::now()).then_some(*start)
    }

    /// Waits with `run`, twice as long as the longest wait of the runs it overlaps, which it
    /// replaces.
    pub(crate) fn failed(&mut self, run: Range<u64>) {
        let delay = self
            .remove_overlapping(&run)
            .map(|delay| (delay * 2).min(MAX_RETRY_DELAY))
            .unwrap_or(RETRY_DELAY);
        self.0
            .insert(run.start, (run.end, Instant::now() + delay, delay));
    }

    pub(crate) fn succeeded(&mut self, run: Range<u64>) {
        self.remove_overlapping(&run);
    }

    /// When the next run is due, or now if one is due already.
    pub(crate) fn next(&self) -> Option<Instant> {
        let next = self.0.values().map(|(_, at, _)| *at).min()?;
        Some(next.max(Instant::now()))
    }

    /// Forgets the runs that were due at `at`.
    pub(crate) fn forget_due(&mut self, at: Instant) {
        self.0.retain(|_, (_, due, _)| *due > at);
    }

    /// Forgets what ends at or before `floor`, which the store no longer keeps.
    fn forget_before(&mut self, floor: u64) {
        self.0.retain(|_, (end, ..)| *end > floor);
    }

    /// Removes the runs that overlap `run`, returning the longest of their waits.
    fn remove_overlapping(&mut self, run: &Range<u64>) -> Option<Duration> {
        let overlapping: Vec<u64> = self
            .0
            .range(..run.end)
            .rev()
            .take_while(|(_, (end, ..))| *end > run.start)
            .map(|(start, _)| *start)
            .collect();
        overlapping
            .into_iter()
            .filter_map(|start| self.0.remove(&start))
            .map(|(_, _, delay)| delay)
            .max()
    }
}

/// The records of `heights` that `peer` has, in height order, without VID common data if
/// `skip_vid_common`. A peer that sends nothing for [`REQUEST_TIMEOUT`], or takes longer than
/// [`RECORDS_DEADLINE`] in all, fails.
pub(crate) async fn fetch(
    peer: &Peer,
    heights: Range<u64>,
    skip_vid_common: bool,
) -> anyhow::Result<Vec<Record>> {
    timeout(
        RECORDS_DEADLINE,
        fetch_records(peer, heights, skip_vid_common),
    )
    .await
    .with_context(|| format!("{peer} took too long to send records"))?
}

async fn fetch_records(
    peer: &Peer,
    heights: Range<u64>,
    skip_vid_common: bool,
) -> anyhow::Result<Vec<Record>> {
    let mut client =
        ChainClient::new(peer.channel.clone()).max_decoding_message_size(MAX_MESSAGE_SIZE);
    let mut stream = client
        .get_records(GetRecordsRequest {
            from: heights.start,
            until: heights.end,
            skip_vid_common,
        })
        .await?
        .into_inner();
    let mut records: Vec<Record> = Vec::new();
    while (records.len() as u64) < heights.end - heights.start {
        let next = timeout(REQUEST_TIMEOUT, stream.message())
            .await
            .with_context(|| format!("{peer} stopped sending"))??;
        let Some(record) = next else {
            break;
        };
        ensure!(
            heights.contains(&record.height),
            "{peer} sent height {} for {heights:?}",
            record.height
        );
        records.push(from_proto(record));
    }
    records.sort_by_key(|record| record.height);
    records.dedup_by_key(|record| record.height);
    Ok(records)
}

/// The payload `commitment` names, unchecked, from `peer`'s payload route, or `None` if `peer` does
/// not have it.
///
/// The route may redirect to an object store, which is read directly. A peer that sends nothing
/// for the read timeout of `http`, or takes longer than [`PAYLOAD_DEADLINE`] in all, fails. The
/// route is taken from the root of the peer's URL, as gRPC takes only its scheme and authority.
async fn fetch_payload(
    http: &reqwest::Client,
    peer: &Peer,
    commitment: &VidCommitment,
) -> anyhow::Result<Option<Bytes>> {
    let route = peer
        .url
        .join(&payload_data::path(&commitment.to_string()))?;
    let read = async {
        let mut response = http.get(route).send().await?;
        match response.status() {
            StatusCode::OK => {},
            StatusCode::NOT_FOUND => return Ok(None),
            status => bail!("{peer} answered {status} for a payload"),
        }
        let length = response.content_length().unwrap_or(0);
        ensure!(
            length <= MAX_PAYLOAD_SIZE as u64,
            "{peer} sent a payload of {length} bytes, over {MAX_PAYLOAD_SIZE}"
        );
        let mut payload = BytesMut::with_capacity(length as usize);
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                payload.len() + chunk.len() <= MAX_PAYLOAD_SIZE,
                "{peer} sent a payload over {MAX_PAYLOAD_SIZE} bytes"
            );
            payload.extend_from_slice(&chunk);
        }
        Ok(Some(payload.freeze()))
    };
    timeout(PAYLOAD_DEADLINE, read)
        .await
        .with_context(|| format!("{peer} took too long to send a payload"))?
}

/// The endpoint of the API service at `url`, with TLS for an `https` URL.
pub(crate) fn endpoint(url: &Url) -> anyhow::Result<Endpoint> {
    let mut endpoint = Endpoint::from_shared(url.to_string())?
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        // A connection is shared by many requests; pings drop one that died without closing.
        .http2_keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
        .keep_alive_while_idle(true);
    if url.scheme() == "https" {
        endpoint = endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?;
    }
    Ok(endpoint)
}

/// The item of `record`, which must be the parent of `child`, certified by `child`'s parent
/// certificate.
fn checked_item(record: &Record, child: &Item) -> anyhow::Result<Item> {
    let mut item = record.item()?;
    let height = item.proposal.height();
    ensure!(
        height == *record.height && height + 1 == child.proposal.height(),
        "a record of height {height} is not the parent of height {}",
        child.proposal.height()
    );
    ensure!(
        item.proposal.commit() == child.proposal.parent_commitment(),
        "the block of height {height} is not the parent of the stored block after it"
    );
    let cert = child.proposal.justify_qc();
    ensure!(
        cert.data.leaf_commit == item.proposal.commit(),
        "the parent certificate of height {} does not certify its parent",
        child.proposal.height()
    );
    // The block commitment covers these only from epochs on.
    ensure!(
        item.proposal.with_epoch
            || (item.proposal.next_epoch_justify_qc().is_none()
                && item.proposal.next_drb_result.is_none()
                && item.proposal.view_change_evidence.is_none()),
        "the block of height {height} has fields its commitment does not cover"
    );
    item.cert1 = cert.clone();
    // The block commitment does not cover a payload the peer filled in.
    item.proposal.unfill_block_payload();
    Ok(item)
}

/// `payload`, encoded again, and its VID common data, if the payload recomputes the payload
/// commitment of `header`.
///
/// Of `common` only the number of storage nodes or their total weight is used, up to
/// [`MAX_VID_WEIGHT`]: the common data is computed from the payload, so none of it is taken
/// unchecked. Computing it encodes the whole payload, so it runs on a blocking thread.
pub(crate) async fn checked_parts(
    header: Header,
    payload: Bytes,
    common: VidCommon,
) -> anyhow::Result<(Bytes, VidCommon)> {
    let weight = match &common {
        VidCommon::V0(common) => ADVZScheme::get_num_storage_nodes(common) as usize,
        VidCommon::V1(common) => common.total_weights,
        VidCommon::V2(common) => common.param.total_weights,
    };
    ensure!(
        (1..=MAX_VID_WEIGHT).contains(&weight),
        "VID common data for a weight of {weight}"
    );
    spawn_blocking(move || {
        let payload = Payload::from_bytes(&payload, header.metadata());
        ensure!(
            payload.ns_table() == header.ns_table(),
            "the namespace table of the payload is not the header's"
        );
        let bytes = payload.encode();
        let ns_table = || parse_ns_table(bytes.len(), &header.ns_table().encode());
        let (commit, common) = match common {
            VidCommon::V0(_) => {
                let disperse = advz_scheme(weight).disperse(&bytes)?;
                (
                    VidCommitment::V0(disperse.commit),
                    VidCommon::V0(disperse.common),
                )
            },
            VidCommon::V1(_) => {
                let param = init_avidm_param(weight)?;
                let commit = AvidMScheme::commit(&param, &bytes, ns_table())
                    .map_err(|err| anyhow!("{err:?}"))?;
                (VidCommitment::V1(commit), VidCommon::V1(param))
            },
            VidCommon::V2(_) => {
                let param = init_avidm_gf2_param(weight)?;
                let (commit, common) = AvidmGf2Scheme::commit(&param, &bytes, ns_table())
                    .map_err(|err| anyhow!("{err:?}"))?;
                (VidCommitment::V2(commit), VidCommon::V2(common))
            },
        };
        ensure!(
            commit == header.payload_commitment(),
            "the payload does not match the header's payload commitment"
        );
        Ok((Bytes::from(bytes.to_vec()), common))
    })
    .await?
}

/// `heights` as runs of consecutive heights, each at most a record request long.
pub(crate) fn runs(heights: &BTreeSet<u64>) -> Vec<Range<u64>> {
    let mut runs: Vec<Range<u64>> = Vec::new();
    for &height in heights {
        match runs.last_mut() {
            Some(run) if run.end == height && run.end - run.start < RECORD_RANGE_LIMIT => {
                run.end += 1
            },
            _ => runs.push(height..height + 1),
        }
    }
    runs
}

pub(crate) fn block(height: u64) -> BlockNumber {
    BlockNumber::new(height)
}
