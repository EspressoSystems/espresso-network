//! The payloads of the chain, in an object store.
//!
//! The store keeps one object per payload, keyed by its VID commitment, so that blocks with the
//! same payload share it and a payload can be stored before its block is decided. Beside the
//! object, it records under the commitment what describes the payload: its [`PayloadInfo`] once it
//! is durable, its [`PayloadIndex`], and whether it is in the object store. Every height whose
//! block has the payload gets these as parts of the [`ChainStore`], whichever comes first, the
//! block or the payload.
//!
//! A payload is durable before it is in the object store if the store stages it on local disk
//! first; see [`Staging`]. A store can keep the newest payloads it wrote in memory, for readers in
//! its process; see [`PayloadStore::with_recent_payloads`].

use std::{
    ops::Range,
    path::PathBuf,
    pin::pin,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use bytes::Bytes;
use espresso_types::{NsTable, PayloadScan};
use futures::{
    Stream, StreamExt, TryStreamExt,
    future::{self, Either},
    stream,
};
use hotshot_metrics::{Histogram, Metrics};
use hotshot_types::data::{BlockNumber, VidCommitment};
use store_api::{
    IndexRefusal, Lookup, PayloadIndex, PayloadInfo, PayloadSource, PayloadStatus, Totals,
    wire::{CHUNK_SIZE, chunks},
};
use tokio::{sync::mpsc, task::JoinHandle};

use self::{
    objects::ObjectWriter,
    recent::RecentPayloads,
    records::{PayloadRecord, Records},
    staging::{StagedWriter, Staging},
};
pub use self::{
    objects::{DEFAULT_UPLOAD_STREAMS, Objects},
    staging::{StagedBytes, UploadMetrics, Uploader},
};
use crate::{chain::ChainStore, with_causes};

#[cfg(all(test, feature = "sqlite", feature = "postgres"))]
mod bench;
#[cfg(test)]
mod conformance;
mod mem;
mod objects;
#[cfg(feature = "postgres")]
mod postgres;
mod recent;
mod records;
#[cfg(feature = "sqlite")]
mod sqlite;
mod staging;

/// How many payloads [`PayloadStore::prune`] asks the records for at a time.
const EXPIRE_PAGE: usize = 256;

/// The size of a chunk from which the store hashes it on several threads; below it, handing it
/// over costs more than it saves, BLAKE3's parallel hashing included.
const PARALLEL_SCAN_BYTES: usize = 128 << 10;

/// How many chunks of a payload wait for its scan, past which writing it waits for the scan.
const SCAN_QUEUE: usize = 16;

/// The payloads of the chain in an object store, with what the store records of them.
///
/// Clones share them.
#[derive(Clone)]
pub struct PayloadStore {
    chain: ChainStore,
    objects: Objects,
    records: Arc<dyn Records>,
    staging: Option<Staging>,
    recent: Option<Arc<RecentPayloads>>,

    /// The threads that scan payloads, if not rayon's global ones.
    scans: Option<Arc<rayon::ThreadPool>>,

    /// How the steps of [`Self::hold`] go, if they are measured.
    hold_metrics: Option<Arc<HoldMetrics>>,
}

impl std::fmt::Debug for PayloadStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PayloadStore").finish_non_exhaustive()
    }
}

impl PayloadStore {
    /// Payloads in `objects` for the heights of `chain`, with their records in memory.
    pub fn memory(chain: ChainStore, objects: Objects) -> Self {
        Self {
            chain,
            objects,
            records: Arc::new(mem::Mem::default()),
            staging: None,
            recent: None,
            scans: None,
            hold_metrics: None,
        }
    }

    /// Payloads in `objects` for the heights of `chain`, with their records in the tables
    /// `payload_*` of the Postgres database of `pool`.
    ///
    /// This creates the tables if they do not exist yet. Several processes can share them.
    #[cfg(feature = "postgres")]
    pub async fn postgres(
        pool: sqlx::PgPool,
        chain: ChainStore,
        objects: Objects,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            chain,
            objects,
            records: Arc::new(postgres::Postgres::new(pool).await?),
            staging: None,
            recent: None,
            scans: None,
            hold_metrics: None,
        })
    }

    /// Payloads in `objects` for the heights of `chain`, with their records in the tables
    /// `payload_*` of the SQLite database of `pool`; see [`crate::sqlite::pool`].
    ///
    /// This creates the tables if they do not exist yet. Only this store and its clones may use
    /// them: open it once per database, and clone it.
    #[cfg(feature = "sqlite")]
    pub async fn sqlite(
        pool: sqlx::SqlitePool,
        chain: ChainStore,
        objects: Objects,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            chain,
            objects,
            records: Arc::new(sqlite::Sqlite::new(pool).await?),
            staging: None,
            recent: None,
            scans: None,
            hold_metrics: None,
        })
    }

    /// The store, staging the payloads [`Self::hold`] writes in `dir` before they are uploaded,
    /// with the uploader that uploads them.
    ///
    /// The uploader must run for as long as the store is written to. `dir` is this process's own,
    /// and must outlive it. Staging lets a payload be reported durable without waiting for the
    /// object store.
    pub async fn staged(mut self, dir: PathBuf) -> anyhow::Result<(Self, Uploader)> {
        let (staging, uploader) = Staging::open(dir, self.clone()).await?;
        self.staging = Some(staging);
        Ok((self, uploader))
    }

    /// The store, keeping the newest payloads [`Self::hold`] writes in memory, up to `bytes` of
    /// them, for its clones to read from the buffers they were written from.
    ///
    /// A kept payload is read from memory as soon as it is durable, staged or not, and wherever
    /// readers could fetch it from the object store. Payloads [`Self::upload`] writes, such as
    /// those repair fetches for old heights, are not kept, so that they do not push out the newest
    /// ones. For a process that both takes payloads from consensus and serves them.
    pub fn with_recent_payloads(mut self, bytes: u64) -> Self {
        self.recent = Some(Arc::new(RecentPayloads::new(bytes)));
        self
    }

    /// The store, scanning payloads on `threads` threads of its own, rather than on rayon's global
    /// ones.
    ///
    /// The scan of a payload hashes its bytes on several threads at once, and a consensus node
    /// waits for it before it votes. Threads of its own keep it from taking every core from
    /// consensus in the same process.
    pub fn with_scan_threads(mut self, threads: usize) -> anyhow::Result<Self> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|n| format!("payload-scan-{n}"))
            .build()?;
        self.scans = Some(Arc::new(pool));
        Ok(self)
    }

    /// The store, measuring the steps of [`Self::hold`] into `metrics`.
    pub fn with_hold_metrics(mut self, metrics: HoldMetrics) -> Self {
        self.hold_metrics = Some(Arc::new(metrics));
        self
    }

    /// How many bytes the store has staged, as it changes, if it stages.
    pub fn staged_bytes(&self) -> Option<StagedBytes> {
        self.staging.as_ref().map(Staging::staged_bytes)
    }

    /// The chain whose heights the payloads describe.
    pub(crate) fn chain(&self) -> &ChainStore {
        &self.chain
    }

    /// What the store holds of the payload `commitment`.
    pub async fn status(&self, commitment: &VidCommitment) -> anyhow::Result<PayloadStatus> {
        let record = self.records.record(commitment).await?.unwrap_or_default();
        Ok(PayloadStatus {
            held: record.info.is_some(),
            stored: record.info.is_some() && record.stored,
        })
    }

    /// The payload `commitment`, or the bytes in `range` of it, cut to the payload.
    ///
    /// A payload the store keeps in memory is read from there. Otherwise, a request for more than a
    /// chunk gets the payload's URL, if readers can reach the object store. `None` until the
    /// payload is in the object store, or, if kept in memory, durable.
    pub async fn read(
        &self,
        commitment: &VidCommitment,
        range: Option<Range<u64>>,
    ) -> anyhow::Result<Option<PayloadSource>> {
        let record = self.records.record(commitment).await?.unwrap_or_default();
        let Some(info) = record.info else {
            return Ok(None);
        };
        let range = range.unwrap_or(0..info.size);
        let end = range.end.min(info.size);
        let start = range.start.min(end);
        let recent = self.recent.as_ref();
        if let Some(slices) = recent.and_then(|recent| recent.get(commitment, start..end)) {
            // An empty range is one empty chunk, as below; readers take no chunk at all as none.
            let slices = match slices.is_empty() {
                true => vec![Bytes::new()],
                false => slices,
            };
            let chunked = slices.into_iter().flat_map(chunks).map(Ok);
            return Ok(Some(PayloadSource::Chunks(stream::iter(chunked).boxed())));
        }
        if !record.stored {
            return Ok(None);
        }
        if end - start > CHUNK_SIZE as u64
            && let Some(url) = self.objects.url(commitment)
        {
            return Ok(Some(PayloadSource::Url(url)));
        }
        if start == end {
            let empty = stream::once(future::ready(Ok(Bytes::new())));
            return Ok(Some(PayloadSource::Chunks(empty.boxed())));
        }
        let Some(bytes) = self.objects.get(commitment, start..end).await? else {
            return Ok(None);
        };
        // An object store may answer with the whole range at once.
        let chunked = bytes.flat_map(|bytes| match bytes {
            Ok(bytes) => Either::Left(stream::iter(chunks(bytes).map(Ok))),
            Err(err) => Either::Right(stream::once(future::ready(Err(err)))),
        });
        Ok(Some(PayloadSource::Chunks(chunked.boxed())))
    }

    /// Makes the payload `commitment` of `size` bytes, which `chunks` gives in order, durable.
    ///
    /// A store that stages payloads stages it, and uploads it later; any other uploads it now.
    /// `ns_table` is the namespace table of a block with the payload. The payload's info and index
    /// are read from its bytes as they pass, so that the store never holds it whole. A payload the
    /// store holds already is not written again, and `chunks` is read to its end all the same.
    pub async fn hold(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        size: u64,
        chunks: impl Stream<Item = anyhow::Result<Bytes>>,
    ) -> anyhow::Result<()> {
        self.keep(commitment, ns_table, size, chunks, true).await
    }

    /// Stores `payload`, whose VID commitment is `commitment`, in the object store now, with its
    /// info and index.
    ///
    /// `ns_table` is the namespace table of a block with the payload. A payload in the object store
    /// already is not written again.
    pub async fn upload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        let size = payload.len() as u64;
        let chunks = stream::once(future::ready(Ok(payload)));
        self.keep(commitment, ns_table, size, chunks, false).await
    }

    /// Records the payload `commitment` in use by a block about to be stored.
    ///
    /// It keeps the payload from expiring under the block.
    pub(crate) async fn use_payload(&self, commitment: &VidCommitment) -> anyhow::Result<()> {
        self.records
            .touch(commitment, &PayloadRecord::default())
            .await
    }

    /// Gives the stored block of `height`, whose payload is `commitment`, what the store records
    /// of the payload, now and as it comes.
    pub(crate) async fn describe(
        &self,
        height: BlockNumber,
        commitment: &VidCommitment,
    ) -> anyhow::Result<()> {
        let record = self.records.record(commitment).await?.unwrap_or_default();
        self.save_parts(height, &record).await?;
        if record.complete() {
            return Ok(());
        }
        // A writer of the record looks for waiting heights after its write, and this looks at the
        // record after the wait is noted, so one of them sees the other.
        self.records.wait(commitment, height).await?;
        let record = self.records.record(commitment).await?.unwrap_or_default();
        self.save_parts(height, &record).await?;
        if record.complete() {
            self.records.unwait(commitment, &[height]).await?;
        }
        Ok(())
    }

    /// Deletes the payloads that no stored block has and that were last in use before `time`.
    ///
    /// Returns how many it deleted. A payload that fails to expire is left for the next prune.
    pub async fn prune(&self, time: SystemTime) -> anyhow::Result<usize> {
        let floor = self.chain.bounds().await?.floor;
        self.records.unwait_below(floor).await?;
        let time = time
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        let mut expired = 0;
        loop {
            let unused = self.records.unused(time, EXPIRE_PAGE).await?;
            let mut settled = 0;
            for commitment in &unused {
                let delete = async {
                    let lookup = Lookup::Payload(*commitment);
                    if self.chain.height_of(&lookup).await?.is_some() {
                        return Ok(false);
                    }
                    self.objects.delete(commitment).await?;
                    Ok(true)
                };
                match self
                    .records
                    .expire(commitment, time, Box::pin(delete))
                    .await
                {
                    Ok(deleted) => {
                        expired += usize::from(deleted);
                        settled += 1;
                    },
                    Err(err) => {
                        tracing::warn!(
                            %commitment,
                            err = %with_causes(&err),
                            "expiring a payload failed",
                        )
                    },
                }
            }
            if unused.len() < EXPIRE_PAGE || settled == 0 {
                return Ok(expired);
            }
        }
    }

    /// Writes the payload `chunks` gives unless the store has it: staged if `stage` and the store
    /// stages, else uploaded.
    async fn keep(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        size: u64,
        chunks: impl Stream<Item = anyhow::Result<Bytes>>,
        stage: bool,
    ) -> anyhow::Result<()> {
        let mut chunks = pin!(chunks);
        let mut laps = Laps::new(self.hold_metrics.as_deref().filter(|_| stage));
        // Before the record is read, so that an expiry of the payload under way ends first, and a
        // later one finds it in use.
        self.records
            .touch(commitment, &PayloadRecord::default())
            .await?;
        let record = self.records.record(commitment).await?.unwrap_or_default();
        if record.stored || (stage && record.info.is_some()) {
            while chunks.try_next().await?.is_some() {}
            // A write that stopped before it filled the heights left them waiting.
            return self.fill(commitment).await;
        }
        // Before the writer, which an error here would leave without an abort.
        let scan = Scan::new(ns_table, size)?;
        let mut kept = self
            .recent
            .as_ref()
            .filter(|recent| stage && size <= recent.limit())
            .map(|_| Vec::new());
        let staging = self.staging.as_ref().filter(|_| stage);
        let mut writer = match staging {
            Some(staging) => Writer::Staged(staging.writer(commitment).await?),
            None => Writer::Object(self.objects.writer(commitment, size).await?),
        };
        let mut scanner = Scanner::new(scan, self.scans.clone());
        laps.lap(|m| &*m.open);
        let written = async {
            while let Some(chunk) = chunks.try_next().await? {
                if let Some(kept) = &mut kept {
                    kept.push(chunk.clone());
                }
                scanner.update(chunk.clone()).await?;
                writer.write(chunk).await?;
            }
            laps.lap(|m| &*m.stream);
            let scanned = scanner.finish().await;
            laps.lap(|m| &*m.scan);
            scanned
        };
        let (info, index) = match written.await {
            Ok(read) => read,
            Err(err) => {
                writer.abort().await;
                return Err(err);
            },
        };
        let staged = writer.finish().await?;
        laps.lap(|m| &*m.finish);
        let update = PayloadRecord {
            info: Some(info),
            index: Some(index),
            stored: staged.is_none(),
        };
        let recorded = self.records.touch(commitment, &update).await;
        if let (Some(staging), Some(staged)) = (staging, staged) {
            // A staged payload without a record would be uploaded only to be deleted.
            if recorded.is_err() {
                staging.discard(&staged).await;
            } else {
                staging.queue(staged);
            }
        }
        recorded?;
        laps.lap(|m| &*m.record);
        if let Some((recent, kept)) = self.recent.as_ref().zip(kept) {
            recent.insert(*commitment, kept);
        }
        self.fill(commitment).await?;
        laps.lap(|m| &*m.fill);
        laps.done();
        Ok(())
    }

    /// Gives the heights that wait for the payload `commitment` what the store records of it.
    async fn fill(&self, commitment: &VidCommitment) -> anyhow::Result<()> {
        let heights = self.records.waiting(commitment).await?;
        if heights.is_empty() {
            return Ok(());
        }
        let record = self.records.record(commitment).await?.unwrap_or_default();
        for height in &heights {
            self.save_parts(*height, &record).await?;
        }
        if record.complete() {
            self.records.unwait(commitment, &heights).await?;
        }
        Ok(())
    }

    async fn save_parts(&self, height: BlockNumber, record: &PayloadRecord) -> anyhow::Result<()> {
        let info = record.info.as_ref();
        let stored = info.is_some() && record.stored;
        self.chain
            .save_payload_parts(height, info, record.index.as_ref(), stored)
            .await
    }
}

/// How long the steps of [`PayloadStore::hold`] take for a payload the store does not hold yet,
/// which a vote on the payload's block waits for, each from the end of the step before.
pub struct HoldMetrics {
    /// Seconds marking the payload in use, reading its record, and opening its writer.
    open: Box<dyn Histogram>,

    /// Seconds until the last chunk has arrived and is written, scanned as far as the scan keeps
    /// up.
    stream: Box<dyn Histogram>,

    /// Seconds the scan takes after the last chunk.
    scan: Box<dyn Histogram>,

    /// Seconds making the written payload durable: syncing the staged file and its directory, or
    /// completing its upload.
    finish: Box<dyn Histogram>,

    /// Seconds recording the payload's info and index.
    record: Box<dyn Histogram>,

    /// Seconds giving the heights that wait for the payload what the store records of it.
    fill: Box<dyn Histogram>,

    /// Seconds of all of these.
    total: Box<dyn Histogram>,
}

impl HoldMetrics {
    /// The histograms in `metrics`.
    pub fn new(metrics: &dyn Metrics) -> Self {
        let histogram = |step: &str| {
            metrics.create_histogram(format!("payload_hold_{step}_seconds"), Some("s".into()))
        };
        Self {
            open: histogram("open"),
            stream: histogram("stream"),
            scan: histogram("scan"),
            finish: histogram("finish"),
            record: histogram("record"),
            fill: histogram("fill"),
            total: histogram("total"),
        }
    }
}

/// Where [`PayloadStore::keep`] writes a payload.
enum Writer {
    Staged(StagedWriter),
    Object(ObjectWriter),
}

impl Writer {
    async fn write(&mut self, bytes: Bytes) -> anyhow::Result<()> {
        match self {
            Self::Staged(writer) => writer.write(bytes).await,
            Self::Object(writer) => writer.write(bytes).await,
        }
    }

    /// Makes the written payload durable; returns the name of the staged file, if staged.
    async fn finish(self) -> anyhow::Result<Option<String>> {
        match self {
            Self::Staged(writer) => writer.finish().await.map(Some),
            Self::Object(writer) => writer.finish().await.map(|_| None),
        }
    }

    async fn abort(self) {
        match self {
            Self::Staged(writer) => writer.abort().await,
            Self::Object(writer) => writer.abort().await,
        }
    }
}

/// Times the steps of one hold, into [`HoldMetrics`] if there are any once it succeeds.
struct Laps<'a> {
    metrics: Option<&'a HoldMetrics>,
    start: Instant,
    last: Instant,
    steps: Vec<(Step, Duration)>,
}

/// Picks the histogram of a step out of [`HoldMetrics`].
type Step = for<'m> fn(&'m HoldMetrics) -> &'m dyn Histogram;

impl<'a> Laps<'a> {
    fn new(metrics: Option<&'a HoldMetrics>) -> Self {
        let now = Instant::now();
        Self {
            metrics,
            start: now,
            last: now,
            steps: Vec::new(),
        }
    }

    /// Ends the step `step` picks, which began when the step before ended.
    fn lap(&mut self, step: Step) {
        let now = Instant::now();
        self.steps.push((step, now - self.last));
        self.last = now;
    }

    /// Records the steps and the whole of the hold, which succeeded.
    fn done(self) {
        let Some(metrics) = self.metrics else {
            return;
        };
        for (step, took) in self.steps {
            step(metrics).add_point(took.as_secs_f64());
        }
        metrics.total.add_point(self.start.elapsed().as_secs_f64());
    }
}

/// Where [`PayloadStore::keep`] scans a payload while it writes it.
pub(crate) enum Scanner {
    /// A small payload, scanned as its chunks come.
    Inline(Box<Scan>),

    /// A larger payload, scanned by a job of its own on a blocking thread, which runs each chunk
    /// through the store's scan threads while the chunk is written.
    Job {
        chunks: mpsc::Sender<Bytes>,
        scanned: JoinHandle<anyhow::Result<(PayloadInfo, PayloadIndex)>>,
    },
}

impl Scanner {
    /// A scanner for `scan`, which runs on `scans` if given, else on rayon's global threads.
    pub(crate) fn new(scan: Scan, scans: Option<Arc<rayon::ThreadPool>>) -> Self {
        if scan.size < PARALLEL_SCAN_BYTES as u64 {
            return Self::Inline(Box::new(scan));
        }
        let (chunks, mut received) = mpsc::channel::<Bytes>(SCAN_QUEUE);
        let scanned = tokio::task::spawn_blocking(move || {
            let mut scan = scan;
            while let Some(chunk) = received.blocking_recv() {
                match &scans {
                    Some(scans) => scans.install(|| scan.update(&chunk))?,
                    None => scan.update(&chunk)?,
                }
            }
            scan.finish()
        });
        Self::Job { chunks, scanned }
    }

    /// Scans the next `chunk` of the payload, or hands it to the job.
    pub(crate) async fn update(&mut self, chunk: Bytes) -> anyhow::Result<()> {
        match self {
            Self::Inline(scan) => scan.update(&chunk),
            Self::Job { chunks, scanned } => {
                if chunks.send(chunk).await.is_ok() {
                    return Ok(());
                }
                // The job stops early only on an error, which then stops the write too.
                match scanned.await? {
                    Err(err) => Err(err),
                    Ok(_) => Err(anyhow::anyhow!("the scan ended before the payload")),
                }
            },
        }
    }

    /// The payload's info and index, once every chunk is scanned.
    pub(crate) async fn finish(self) -> anyhow::Result<(PayloadInfo, PayloadIndex)> {
        match self {
            Self::Inline(scan) => scan.finish(),
            Self::Job { chunks, scanned } => {
                drop(chunks);
                scanned.await?
            },
        }
    }
}

/// What the store reads from a payload as its bytes pass: its info and its index.
pub(crate) struct Scan {
    size: u64,
    blake3: blake3::Hasher,
    payload: PayloadScan,
}

impl Scan {
    /// A scan of a payload of `size` bytes whose namespace table is `ns_table`.
    pub(crate) fn new(ns_table: &NsTable, size: u64) -> anyhow::Result<Self> {
        Ok(Self {
            size,
            blake3: blake3::Hasher::new(),
            payload: PayloadScan::new(ns_table, usize::try_from(size)?),
        })
    }

    /// Reads the next `bytes` of the payload, hashing them on several threads unless they are few.
    fn update(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        let Self {
            blake3, payload, ..
        } = self;
        if bytes.len() < PARALLEL_SCAN_BYTES {
            payload.update(bytes)?;
            blake3.update(bytes);
            return Ok(());
        }
        let (scanned, _) = rayon::join(|| payload.update(bytes), || blake3.update_rayon(bytes));
        Ok(scanned?)
    }

    /// The payload's info and index, once the whole payload is read.
    ///
    /// The index counts as main's query service counts: a namespace's bytes are its range of the
    /// payload, and a namespace is listed once it has a transaction.
    fn finish(self) -> anyhow::Result<(PayloadInfo, PayloadIndex)> {
        let scanned = self.payload.finish()?;
        let info = PayloadInfo {
            blake3: *self.blake3.finalize().as_bytes(),
            size: self.size,
            num_transactions: scanned.num_transactions as u64,
        };
        let namespaces = match scanned.index {
            Ok(namespaces) => namespaces,
            Err(refusal) => {
                let refused = match refusal {
                    espresso_types::IndexRefusal::NamespaceTable(_) => IndexRefusal::NamespaceTable,
                    espresso_types::IndexRefusal::OverlappingTransactions => {
                        IndexRefusal::OverlappingTransactions
                    },
                };
                let index = PayloadIndex {
                    refused: Some(refused),
                    ..Default::default()
                };
                return Ok((info, index));
            },
        };
        let mut index = PayloadIndex {
            total: Totals {
                transactions: 0,
                bytes: self.size,
            },
            ..Default::default()
        };
        for namespace in namespaces {
            let transactions = namespace.transactions.len() as u64;
            if transactions == 0 {
                continue;
            }
            index.total.transactions += transactions;
            let totals = Totals {
                transactions,
                bytes: namespace.byte_len as u64,
            };
            index.namespaces.push((namespace.id, totals));
            index.transactions.extend(namespace.transactions);
            index.ranges.extend(
                namespace
                    .ranges
                    .into_iter()
                    .map(|range| range.start as u64..range.end as u64),
            );
        }
        Ok((info, index))
    }
}
