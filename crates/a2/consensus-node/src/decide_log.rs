//! The [`DecideLog`] service, which shares the decide log and the payloads out among the
//! deployment's stores.
//!
//! A dispatcher finds the entries of the decide log, also those of heights decided late, and
//! queues each once. Each subscription takes what it is sent from that queue, one entry at a
//! time, so that the entries are shared out among the stores; what a subscription was sent and
//! the store did not acknowledge goes back to the queue when it ends. See
//! `proto/espresso/consensus/v1/decide_log.proto` in consensus-api for the service.

use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use consensus_api::{
    BODY_FORMAT, DecideLogServer, FINALITY_VIEWS,
    proto::{
        AckPayloadRequest, AckRequest, AckResponse, Decided, PayloadChunk, PayloadHead,
        PayloadOffer, Progress, ServiceRecords, StakeEvents, StakeTable, Start, SubscribeRequest,
        SubscribeResponse, TakePayloadsRequest, decide_log_server::DecideLog,
        payload_offer::Event as OfferEvent, subscribe_response::Event,
    },
};
use consensus_store::Store;
use espresso_types::v0_3::EventKey;
use futures::{Stream, StreamExt, stream};
use hotshot_types::{
    data::{VidCommitment, ViewNumber},
    traits::node_implementation::NodeType,
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tonic::{Request, Response, Status};
use tracing::warn;

pub use self::source::StakeTables;
use self::{source::StoreSource, work::WorkQueue};
use crate::{
    payloads::{Offer, PayloadQueue},
    store::ConsensusStore,
};

mod source;
mod work;

/// The largest payload chunk sent of an offered payload.
const CHUNK_SIZE: usize = 1 << 20;

/// How many entries the server reads from the store at a time.
const BATCH: usize = 64;

/// How often a subscription looks again for more service records of the newest epoch, which
/// validators send as the epoch starts.
const RECORDS_INTERVAL: Duration = match cfg!(test) {
    true => Duration::from_millis(100),
    false => Duration::from_secs(5),
};

/// How often a subscription looks again at the stored membership of recent epochs, which
/// membership stores an epoch after its stake table.
const MEMBERSHIP_INTERVAL: Duration = match cfg!(test) {
    true => Duration::from_millis(100),
    false => Duration::from_secs(5),
};

/// How often a subscription looks for L1 stake-table events the node holds and did not send yet.
const EVENTS_INTERVAL: Duration = match cfg!(test) {
    true => Duration::from_millis(100),
    false => Duration::from_secs(5),
};

/// How many L1 stake-table events one message carries at most.
const EVENTS_PAGE: usize = 1000;

/// How many bytes of encoded L1 stake-table events one message carries at most, besides the
/// first event, well below the 4 MiB a gRPC client takes by default.
const EVENTS_BYTES: usize = match cfg!(test) {
    true => 1 << 14,
    false => 1 << 20,
};

/// How long the dispatcher waits before reading the store again after a read failed.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The gRPC service over `store` and `payloads`, and the dispatcher that finds the entries its
/// subscriptions share out, which must run as long as the service.
///
/// The chain of `store` has epochs of `epoch_height` blocks, and the subscriptions get the stake
/// tables of `stake_tables`.
pub fn server<T: NodeType, S: Store>(
    store: ConsensusStore<T, S>,
    epoch_height: u64,
    stake_tables: Arc<dyn StakeTables>,
    payloads: PayloadQueue,
) -> (
    DecideLogServer<impl DecideLog>,
    impl Future<Output = ()> + Send,
) {
    let source = StoreSource::new(store, epoch_height, stake_tables);
    let (service, dispatcher) = service(Arc::new(source), payloads);
    (DecideLogServer::new(service), dispatcher)
}

/// What the service serves: the decide log and the stake tables and service records its entries
/// need. Apart from the store, only tests implement it.
#[async_trait]
trait Source: Send + Sync + 'static {
    /// The entries from height `from` on, at most `limit`, in height order.
    async fn decided(&self, from: u64, limit: usize) -> anyhow::Result<Vec<Decided>>;

    /// The earliest height whose entry is still kept, if any.
    async fn earliest(&self) -> anyhow::Result<Option<u64>>;

    /// Changes after each durable write that adds entries, including those of heights decided
    /// late.
    fn changes(&self) -> watch::Receiver<u64>;

    /// Frees the entries of the heights in `ranges`.
    async fn ack(&self, ranges: Vec<Range<u64>>) -> anyhow::Result<()>;

    /// The encoded stake table of `epoch` and what this node stores of the epoch's membership, if
    /// this node has built the table.
    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Option<StakeTable>>;

    /// The encoded service records this node holds for `epoch`.
    async fn service_records(&self, epoch: u64) -> anyhow::Result<Vec<Bytes>>;

    /// The first `limit` L1 stake-table events from `from` on that this node holds, and the L1
    /// block up to which it holds every event.
    async fn stake_events(
        &self,
        from: EventKey,
        limit: usize,
    ) -> anyhow::Result<membership::StakeEvents>;
}

/// The service over `source` and `payloads`, and its dispatcher.
fn service<S: Source>(
    source: Arc<S>,
    payloads: PayloadQueue,
) -> (Service<S>, impl Future<Output = ()> + Send) {
    let work = WorkQueue::new(BATCH);
    let (progress, progress_rx) = watch::channel(0);
    let dispatcher = Dispatcher::new(source.clone(), work.clone(), progress);
    let service = Service {
        source,
        work,
        progress: progress_rx,
        payloads,
    };
    (service, dispatcher.run())
}

struct Service<S> {
    source: Arc<S>,

    /// The heights of the entries the subscriptions take, each one at a time, and where a
    /// subscription that ends puts back what it was sent and is not freed yet.
    work: WorkQueue,

    /// The view of the newest entry the dispatcher found.
    progress: watch::Receiver<u64>,

    /// The payloads offered before their blocks are decided.
    payloads: PayloadQueue,
}

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[async_trait]
impl<S: Source> DecideLog for Service<S> {
    type SubscribeStream = BoxStream<SubscribeResponse>;
    type TakePayloadsStream = BoxStream<PayloadOffer>;

    async fn subscribe(
        &self,
        request: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let events_until = request.into_inner().events_until;
        let (tx, rx) = mpsc::channel(BATCH);
        // The feed runs as part of the stream, and stops with it when the subscriber goes away.
        let feed = Feed {
            source: self.source.clone(),
            tx,
            work: self.work.clone(),
            progress: self.progress.clone(),
            sent: Sent {
                work: BTreeSet::new(),
                queue: self.work.clone(),
            },
            epochs: None,
            stake_tables: BTreeMap::new(),
            membership_checked: Instant::now(),
            records: None,
            events: Events {
                next: events_until.map_or((0, 0), |until| (until.saturating_add(1), 0)),
                until: events_until,
                checked: None,
            },
        };
        let feed = stream::once(feed.run()).filter_map(|()| async { None });
        Ok(Response::new(Box::pin(stream::select(
            receiver_stream(rx),
            feed,
        ))))
    }

    async fn ack(&self, request: Request<AckRequest>) -> Result<Response<AckResponse>, Status> {
        let ranges = request
            .into_inner()
            .ranges
            .into_iter()
            .map(|range| range.start..range.end)
            .collect();
        self.source.ack(ranges).await.map_err(internal)?;
        Ok(Response::new(AckResponse {}))
    }

    async fn take_payloads(
        &self,
        _: Request<TakePayloadsRequest>,
    ) -> Result<Response<Self::TakePayloadsStream>, Status> {
        let (tx, rx) = mpsc::channel(BATCH);
        let mut taker = self.payloads.subscribe();
        // Runs as part of the stream, and stops with it, giving back what was not acknowledged.
        let feed = async move {
            loop {
                let offer = taker.next().await;
                if send_offer(&tx, &offer).await.is_err() {
                    return;
                }
            }
        };
        let feed = stream::once(feed).filter_map(|()| async { None });
        Ok(Response::new(Box::pin(stream::select(
            receiver_stream(rx),
            feed,
        ))))
    }

    /// An acknowledgement of a payload the queue does not hold, or names in a way this node
    /// never sends, is ignored: it frees nothing.
    async fn ack_payload(
        &self,
        request: Request<AckPayloadRequest>,
    ) -> Result<Response<AckResponse>, Status> {
        let r = request.into_inner();
        if let Ok(VidCommitment::V2(commitment)) = bincode::deserialize(&r.payload_commitment) {
            self.payloads.ack((ViewNumber::new(r.view), commitment));
        }
        Ok(Response::new(AckResponse {}))
    }
}

/// Finds the entries of the decide log and the heights decided late, and queues each once for
/// the subscriptions to share out.
struct Dispatcher<S> {
    source: Arc<S>,
    queue: WorkQueue,
    progress: watch::Sender<u64>,

    /// The next height to read in order.
    cursor: u64,

    /// The view of the newest entry found.
    newest_view: u64,

    /// Heights skipped as missing, by first height, with the end and the view of the entry
    /// after them, which bounds theirs.
    missing: BTreeMap<u64, (u64, u64)>,
}

impl<S: Source> Dispatcher<S> {
    fn new(source: Arc<S>, queue: WorkQueue, progress: watch::Sender<u64>) -> Self {
        Self {
            source,
            queue,
            progress,
            cursor: 0,
            newest_view: 0,
            missing: BTreeMap::new(),
        }
    }

    /// Finds what the decide log holds, then whatever it gets, for as long as it changes. It
    /// starts at the earliest entry kept, and notes the heights before it as missing too: one of
    /// them can still be decided late.
    async fn run(mut self) {
        let mut changes = self.source.changes();
        loop {
            changes.borrow_and_update();
            if let Err(err) = self.pass().await {
                warn!("reading the decide log failed: {err:#}");
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// Queues the new entries, then the late ones, then forgets what is final.
    async fn pass(&mut self) -> anyhow::Result<()> {
        self.find_new().await?;
        self.find_late_entries().await?;
        let newest = self.newest_view;
        let is_final = |view: u64| view + FINALITY_VIEWS <= newest;
        self.missing.retain(|_, (_, view)| !is_final(*view));
        Ok(())
    }

    /// Queues the entries from the cursor on, noting the heights skipped.
    async fn find_new(&mut self) -> anyhow::Result<()> {
        loop {
            let entries = self.source.decided(self.cursor, BATCH).await?;
            let read_all = entries.len() < BATCH;
            for entry in entries {
                if entry.height > self.cursor {
                    self.missing.insert(self.cursor, (entry.height, entry.view));
                }
                self.cursor = entry.height + 1;
                self.found(&entry).await;
            }
            if read_all {
                return Ok(());
            }
        }
    }

    /// Queues the entries of heights skipped as missing that have been decided since.
    async fn find_late_entries(&mut self) -> anyhow::Result<()> {
        for (start, (end, view)) in std::mem::take(&mut self.missing) {
            let mut next = start;
            for entry in self.decided_before(start, end).await? {
                if entry.height > next {
                    self.missing.insert(next, (entry.height, view));
                }
                next = entry.height + 1;
                self.found(&entry).await;
            }
            if next < end {
                self.missing.insert(next, (end, view));
            }
        }
        Ok(())
    }

    /// The entries from `start` up to `end`, read a batch at a time, so that a long range with
    /// few entries costs a single read.
    async fn decided_before(&self, start: u64, end: u64) -> anyhow::Result<Vec<Decided>> {
        let mut found = Vec::new();
        let mut from = start;
        loop {
            let entries = self.source.decided(from, BATCH).await?;
            let read_all = entries.len() < BATCH;
            for entry in entries {
                if entry.height >= end {
                    return Ok(found);
                }
                from = entry.height + 1;
                found.push(entry);
            }
            if read_all {
                return Ok(found);
            }
        }
    }

    /// Reports the view of `entry` if it is the newest, then queues `entry`, once a
    /// subscription has taken enough of what is queued. The report does not wait, as
    /// subscribers need the newest view to acknowledge what they hold.
    async fn found(&mut self, entry: &Decided) {
        self.newest_view = self.newest_view.max(entry.view);
        let newest = self.newest_view;
        self.progress.send_if_modified(|view| {
            let advanced = *view < newest;
            *view = newest;
            advanced
        });
        self.queue.push(entry.height).await;
    }
}

/// Sends a subscriber its share of the decide log, the newest view, and what the epochs of its
/// entries need.
struct Feed<S> {
    source: Arc<S>,
    tx: mpsc::Sender<Result<SubscribeResponse, Status>>,
    work: WorkQueue,
    progress: watch::Receiver<u64>,

    /// What was sent and may not be freed yet.
    sent: Sent,

    /// The epochs of the first and of the newest entry sent.
    epochs: Option<(u64, u64)>,

    /// The epochs whose stake tables are sent, each with a digest of the membership sent with it.
    stake_tables: BTreeMap<u64, u64>,

    /// When the membership of recent epochs was last looked at again.
    membership_checked: Instant,

    /// The epoch whose records were last sent, how many, and when they were last looked for.
    records: Option<(u64, usize, Instant)>,

    /// The L1 stake-table events sent.
    events: Events,
}

/// The L1 stake-table events a subscription was sent.
struct Events {
    /// The first event not sent yet.
    next: EventKey,

    /// The L1 block up to which the subscriber holds every event, if any.
    until: Option<u64>,

    /// When the node's events were last looked at.
    checked: Option<Instant>,
}

/// The subscription ended, or the source failed and the subscriber was told.
struct Stop;

/// What a subscription sent, which goes back into the queue when the subscription ends, as
/// whatever of it is freed by then is skipped when it is taken again.
struct Sent {
    work: BTreeSet<u64>,
    queue: WorkQueue,
}

impl Drop for Sent {
    fn drop(&mut self) {
        self.queue.give_back(std::mem::take(&mut self.work));
    }
}

impl<S: Source> Feed<S> {
    /// Sends `Start`, then the work it takes and the newest view, until the subscriber goes
    /// away.
    async fn run(mut self) {
        let _ = self.serve().await;
    }

    async fn serve(&mut self) -> Result<(), Stop> {
        let earliest = self.ok(self.source.earliest().await).await?;
        let newest_view = *self.progress.borrow_and_update();
        self.send(Event::Start(Start {
            earliest_height: earliest,
            body_format: BODY_FORMAT,
            finality_views: FINALITY_VIEWS,
            newest_view,
        }))
        .await?;
        loop {
            tokio::select! {
                height = self.work.take() => {
                    self.sent.work.insert(height);
                    self.deliver(height).await?;
                },
                changed = self.progress.changed() => {
                    if changed.is_err() {
                        return Err(Stop);
                    }
                    let newest_view = *self.progress.borrow_and_update();
                    self.send(Event::Progress(Progress { newest_view })).await?;
                    self.forget_freed().await?;
                },
                () = self.tx.closed() => return Err(Stop),
            }
            self.send_stake_tables().await?;
            self.send_records().await?;
            self.send_events().await?;
        }
    }

    /// Sends the entry at `height`, reading it only now, so that at most one is held at a time.
    /// An entry freed since it was queued is skipped.
    async fn deliver(&mut self, height: u64) -> Result<(), Stop> {
        let entry = self.ok(self.source.decided(height, 1).await).await?;
        match entry.into_iter().next() {
            Some(entry) if entry.height == height => self.send_entry(entry).await,
            _ => {
                self.sent.work.remove(&height);
                Ok(())
            },
        }
    }

    /// Forgets what was sent of heights before the earliest the decide log keeps, which are
    /// freed.
    async fn forget_freed(&mut self) -> Result<(), Stop> {
        let earliest = self.ok(self.source.earliest().await).await?;
        self.sent
            .work
            .retain(|height| earliest.is_some_and(|earliest| *height >= earliest));
        Ok(())
    }

    /// Sends the stake tables of the epochs from the first entry's to two after the newest
    /// entry's, the furthest one the node can know, as the node builds them.
    ///
    /// Membership stores an epoch's stake and validators only once it installs the next epoch, so
    /// the table of an epoch from the one before the newest on is sent again, looked at at most
    /// every [`MEMBERSHIP_INTERVAL`], when the membership stored with it has changed.
    async fn send_stake_tables(&mut self) -> Result<(), Stop> {
        let Some((first, newest)) = self.epochs else {
            return Ok(());
        };
        let recheck = self.membership_checked.elapsed() >= MEMBERSHIP_INTERVAL;
        if recheck {
            self.membership_checked = Instant::now();
        }
        for epoch in first..=newest + 2 {
            let sent = self.stake_tables.get(&epoch).copied();
            if sent.is_some() && !(recheck && epoch + 1 >= newest) {
                continue;
            }
            let Some(table) = self.ok(self.source.stake_table(epoch).await).await? else {
                continue;
            };
            let mut hasher = DefaultHasher::new();
            table.membership.hash(&mut hasher);
            let digest = hasher.finish();
            if sent == Some(digest) {
                continue;
            }
            self.send(Event::StakeTable(table)).await?;
            self.stake_tables.insert(epoch, digest);
        }
        Ok(())
    }

    /// Sends the records of the newest entry's epoch once the node holds any, and again
    /// whenever it holds more, looking at most every [`RECORDS_INTERVAL`].
    async fn send_records(&mut self) -> Result<(), Stop> {
        let Some((_, epoch)) = self.epochs else {
            return Ok(());
        };
        let sent = match self.records {
            Some((sent_epoch, count, at)) if sent_epoch == epoch => {
                if at.elapsed() < RECORDS_INTERVAL {
                    return Ok(());
                }
                count
            },
            _ => 0,
        };
        let records = self.ok(self.source.service_records(epoch).await).await?;
        let count = records.len();
        if count > sent {
            self.send(Event::ServiceRecords(ServiceRecords { epoch, records }))
                .await?;
        }
        self.records = Some((epoch, count.max(sent), Instant::now()));
        Ok(())
    }

    /// Sends the events the node holds after those sent, in pages of at most [`EVENTS_PAGE`]
    /// events and [`EVENTS_BYTES`] bytes, looking at most every [`EVENTS_INTERVAL`].
    ///
    /// A full page may end within an L1 block whose other events follow, so it claims every
    /// event only up to the block before its last. L1 block 0 holds no stake-table events, as
    /// the contract is deployed later, so a full page never ends in it.
    async fn send_events(&mut self) -> Result<(), Stop> {
        if self
            .events
            .checked
            .is_some_and(|at| at.elapsed() < EVENTS_INTERVAL)
        {
            return Ok(());
        }
        loop {
            let page = self
                .source
                .stake_events(self.events.next, EVENTS_PAGE)
                .await;
            let mut page = self.ok(page).await?;
            let Some(held) = page.until else {
                break;
            };
            let mut events = b"[".to_vec();
            let mut taken = 0;
            for event in &page.events {
                let encoded = self
                    .ok(serde_json::to_vec(event).map_err(Into::into))
                    .await?;
                if taken > 0 && events.len() + encoded.len() > EVENTS_BYTES {
                    break;
                }
                if taken > 0 {
                    events.push(b',');
                }
                events.extend(encoded);
                taken += 1;
            }
            events.push(b']');
            let full = taken == EVENTS_PAGE || taken < page.events.len();
            page.events.truncate(taken);
            let until = match (full, page.events.last()) {
                (true, Some(((block, _), _))) => {
                    let before = block
                        .checked_sub(1)
                        .context("stake-table events at L1 block 0");
                    held.min(self.ok(before).await?)
                },
                _ => held,
            };
            if page.events.is_empty() && self.events.until.is_some_and(|sent| sent >= until) {
                break;
            }
            if let Some(((block, index), _)) = page.events.last() {
                self.events.next = (*block, index + 1);
            }
            self.send(Event::StakeEvents(StakeEvents {
                until,
                events: events.into(),
            }))
            .await?;
            self.events.until = Some(self.events.until.map_or(until, |sent| sent.max(until)));
            if !full {
                break;
            }
        }
        self.events.checked = Some(Instant::now());
        Ok(())
    }

    async fn send_entry(&mut self, entry: Decided) -> Result<(), Stop> {
        self.epochs = Some(match self.epochs {
            Some((first, newest)) => (first.min(entry.epoch), newest.max(entry.epoch)),
            None => (entry.epoch, entry.epoch),
        });
        self.send(Event::Decided(entry)).await
    }

    async fn send(&self, event: Event) -> Result<(), Stop> {
        self.tx
            .send(Ok(SubscribeResponse { event: Some(event) }))
            .await
            .map_err(|_| Stop)
    }

    /// The value of `result`; an error is sent to the subscriber and stops the feed.
    async fn ok<T>(&self, result: anyhow::Result<T>) -> Result<T, Stop> {
        match result {
            Ok(value) => Ok(value),
            Err(err) => {
                let _ = self.tx.send(Err(internal(err))).await;
                Err(Stop)
            },
        }
    }
}

/// Sends `offer` as its head and then its chunks.
async fn send_offer(
    tx: &mpsc::Sender<Result<PayloadOffer, Status>>,
    offer: &Offer,
) -> Result<(), Stop> {
    let send = |event| async {
        tx.send(Ok(PayloadOffer { event: Some(event) }))
            .await
            .map_err(|_| Stop)
    };
    let payload_commitment = bincode::serialize(&VidCommitment::V2(offer.commitment))
        .expect("a commitment encodes")
        .into();
    send(OfferEvent::Head(PayloadHead {
        view: *offer.view,
        payload_commitment,
        ns_table: offer.ns_table.clone(),
        size: offer.payload.len() as u64,
    }))
    .await?;
    let mut start = 0;
    while start < offer.payload.len() {
        let end = (start + CHUNK_SIZE).min(offer.payload.len());
        send(OfferEvent::Chunk(PayloadChunk {
            data: offer.payload.slice(start..end),
        }))
        .await?;
        start = end;
    }
    Ok(())
}

fn receiver_stream<T: Send + 'static>(rx: mpsc::Receiver<Result<T, Status>>) -> BoxStream<T> {
    Box::pin(stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

fn internal(err: anyhow::Error) -> Status {
    Status::internal(format!("{err:#}"))
}

#[cfg(test)]
mod tests;
