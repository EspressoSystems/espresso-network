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
//! first; see [`Staging`].

use std::{
    ops::Range,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use bytes::{Bytes, BytesMut};
use committable::Committable;
use espresso_types::{NsTable, Payload, SeqTypes};
use futures::{
    StreamExt, TryStreamExt,
    future::{self, Either},
    stream,
};
use hotshot_query_service_types::availability::QueryablePayload;
use hotshot_types::{
    data::{BlockNumber, VidCommitment},
    traits::{BlockPayload, block_contents::BlockHeader},
};
use store_api::{
    Lookup, PayloadIndex, PayloadInfo, PayloadSource, PayloadStatus, Totals,
    wire::{CHUNK_SIZE, chunks},
};

pub use self::{objects::Objects, staging::Uploader};
use self::{
    records::{PayloadRecord, Records},
    staging::Staging,
};
use crate::chain::ChainStore;

#[cfg(test)]
mod conformance;
mod mem;
mod objects;
#[cfg(feature = "postgres")]
mod postgres;
mod records;
#[cfg(feature = "sqlite")]
mod sqlite;
mod staging;

/// How many payloads [`PayloadStore::prune`] asks the records for at a time.
const EXPIRE_PAGE: usize = 256;

/// How many payloads [`PayloadStore::index_missing`] asks the records for at a time.
const INDEX_PAGE: usize = 256;

/// The payloads of the chain in an object store, with what the store records of them.
///
/// Clones share them.
#[derive(Clone)]
pub struct PayloadStore {
    chain: ChainStore,
    objects: Objects,
    records: Arc<dyn Records>,
    staging: Option<Staging>,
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
        })
    }

    /// The store, staging the payloads [`Self::hold`] writes in `dir` before they are uploaded,
    /// with the uploader that uploads them.
    ///
    /// The uploader must run for as long as the store is written to. `dir` is this process's own,
    /// and must outlive it. Staging lets a payload be reported durable without waiting for the
    /// object store, and suits a store on a machine of its own; a store in the consensus node's
    /// process would only add a copy on the node's own machine, so it uploads instead.
    pub async fn staged(mut self, dir: PathBuf) -> anyhow::Result<(Self, Uploader)> {
        let (staging, uploader) = Staging::open(dir, self.clone()).await?;
        self.staging = Some(staging);
        Ok((self, uploader))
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
    /// A request for more than a chunk gets the payload's URL, if readers can reach the object
    /// store. `None` until the payload is in the object store.
    pub async fn read(
        &self,
        commitment: &VidCommitment,
        range: Option<Range<u64>>,
    ) -> anyhow::Result<Option<PayloadSource>> {
        let record = self.records.record(commitment).await?.unwrap_or_default();
        let (Some(info), true) = (record.info, record.stored) else {
            return Ok(None);
        };
        let range = range.unwrap_or(0..info.size);
        let end = range.end.min(info.size);
        let start = range.start.min(end);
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

    /// Makes `payload`, whose VID commitment is `commitment`, durable.
    ///
    /// A store that stages payloads stages it, and uploads it later; any other uploads it now.
    /// `ns_table` is the namespace table of a block with the payload. A payload the store holds
    /// already is not written again.
    pub async fn hold(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        self.keep(commitment, ns_table, payload, true).await
    }

    /// Stores `payload`, whose VID commitment is `commitment`, in the object store now.
    ///
    /// `ns_table` is the namespace table of a block with the payload. A payload in the object store
    /// already is not written again.
    pub async fn upload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        self.keep(commitment, ns_table, payload, false).await
    }

    /// Records the index of `payload`, whose VID commitment is `commitment`.
    ///
    /// It is apart from [`Self::hold`], since a payload is reported durable without waiting for
    /// its index, which hashes every transaction.
    pub async fn index(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        // Before the record is read, so that the index is not written after the payload expired,
        // with nothing to delete it.
        self.records
            .touch(commitment, &PayloadRecord::default())
            .await?;
        let record = self.records.record(commitment).await?.unwrap_or_default();
        if record.index.is_some() {
            // A write that stopped before it filled the heights left them waiting.
            return self.fill(commitment).await;
        }
        let ns_table = ns_table.clone();
        let index = tokio::task::spawn_blocking(move || index_of(&payload, &ns_table)).await?;
        let update = PayloadRecord {
            index: Some(index),
            ..Default::default()
        };
        self.records.touch(commitment, &update).await?;
        self.fill(commitment).await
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

    /// Indexes the payloads in the object store that heights wait for and that have no index.
    ///
    /// The index of a held payload is computed after it is reported durable, and can be skipped,
    /// fail or be lost to a restart; this computes it from the object store. Returns how many
    /// payloads it indexed. A payload that fails is left for the next run.
    pub async fn index_missing(&self) -> anyhow::Result<usize> {
        let mut after = None;
        let mut indexed = 0;
        loop {
            let page = self.records.unindexed(after.as_ref(), INDEX_PAGE).await?;
            for (commitment, height) in &page {
                // The namespace table comes from a block with the payload.
                let index = async {
                    let Some(item) = self.chain.item(*height).await? else {
                        return Ok(false);
                    };
                    let ns_table = item.proposal.block_header().metadata().clone();
                    let record = self.records.record(commitment).await?;
                    let Some(info) = record.and_then(|record| record.info) else {
                        return Ok(false);
                    };
                    let mut payload = BytesMut::new();
                    if info.size > 0 {
                        let Some(mut chunks) = self.objects.get(commitment, 0..info.size).await?
                        else {
                            return Ok(false);
                        };
                        while let Some(chunk) = chunks.try_next().await? {
                            payload.extend_from_slice(&chunk);
                        }
                    }
                    self.index(commitment, &ns_table, payload.freeze()).await?;
                    anyhow::Ok(true)
                };
                match index.await {
                    Ok(done) => indexed += usize::from(done),
                    Err(err) => tracing::warn!(%commitment, "indexing a payload failed: {err:#}"),
                }
            }
            if page.len() < INDEX_PAGE {
                return Ok(indexed);
            }
            after = page.last().map(|(commitment, _)| *commitment);
        }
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
                    Err(err) => tracing::warn!(%commitment, "expiring a payload failed: {err:#}"),
                }
            }
            if unused.len() < EXPIRE_PAGE || settled == 0 {
                return Ok(expired);
            }
        }
    }

    /// Writes `payload` unless the store has it: staged if `stage` and the store stages, else
    /// uploaded.
    async fn keep(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
        stage: bool,
    ) -> anyhow::Result<()> {
        // Before the record is read, so that an expiry of the payload under way ends first, and a
        // later one finds it in use.
        self.records
            .touch(commitment, &PayloadRecord::default())
            .await?;
        let record = self.records.record(commitment).await?.unwrap_or_default();
        if record.stored || (stage && record.info.is_some()) {
            // A write that stopped before it filled the heights left them waiting.
            return self.fill(commitment).await;
        }
        let ns_table = ns_table.clone();
        let described = payload.clone();
        let info = tokio::task::spawn_blocking(move || info_of(&described, &ns_table)).await?;
        let staging = self.staging.as_ref().filter(|_| stage);
        let staged = match staging {
            Some(staging) => Some(staging.stage(commitment, &payload).await?),
            None => {
                self.objects.put(commitment, payload).await?;
                None
            },
        };
        let update = PayloadRecord {
            info: Some(info),
            index: None,
            stored: staged.is_none(),
        };
        self.records.touch(commitment, &update).await?;
        if let (Some(staging), Some(staged)) = (staging, staged) {
            staging.queue(staged);
        }
        self.fill(commitment).await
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

/// The info of `payload`, whose namespace table is `ns_table`.
fn info_of(payload: &[u8], ns_table: &NsTable) -> PayloadInfo {
    let decoded = Payload::from_bytes(payload, ns_table);
    PayloadInfo {
        blake3: *blake3::hash(payload).as_bytes(),
        size: payload.len() as u64,
        num_transactions: decoded.num_transactions(ns_table) as u64,
    }
}

/// The index of `payload`, whose namespace table is `ns_table`.
///
/// It counts as main's query service counts: a namespace's bytes are its range of the payload,
/// and a namespace is listed once it has a transaction.
fn index_of(payload: &[u8], ns_table: &NsTable) -> PayloadIndex {
    let decoded = Payload::from_bytes(payload, ns_table);
    let byte_len = decoded.byte_len();
    let mut index = PayloadIndex {
        total: Totals {
            transactions: 0,
            bytes: payload.len() as u64,
        },
        ..Default::default()
    };
    for (position, transaction) in QueryablePayload::<SeqTypes>::enumerate(&decoded, ns_table) {
        index.transactions.push(transaction.commit());
        index.total.transactions += 1;
        let namespace = transaction.namespace();
        match index.namespaces.iter_mut().find(|(id, _)| *id == namespace) {
            Some((_, totals)) => totals.transactions += 1,
            None => {
                let range = ns_table.ns_range(&position.ns_index, &byte_len);
                let totals = Totals {
                    transactions: 1,
                    bytes: range.as_block_range().len() as u64,
                };
                index.namespaces.push((namespace, totals));
            },
        }
    }
    index
}
