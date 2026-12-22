//! The record of the chain a deployment keeps.
//!
//! The store holds one [`Item`] per block height: the proposal of the block and the certificate
//! that certifies it, which the hash chain fixes. Everything else about a height is kept apart, as
//! [`Parts`]: what is known of the payload, the VID common data, the `Certificate2` that decided
//! the block directly, at an epoch root the light client state certificate, and the state after
//! the block. A height can have its item without them, and they are filled in later, each when it
//! can be checked. The store also finds the height of a block by its hash, its header's commitment
//! or its payload's commitment, and a transaction by its hash.
//!
//! The payload itself is not stored here but in the [`PayloadStore`](crate::payload::PayloadStore),
//! which gives each height what it records of the payload.
//!
//! Writes are idempotent by height, so writers need not coordinate. Every committed write that
//! changes something is announced through [`ChainStore::changes`], whichever process made it, so
//! readers learn about new heights from the store alone and need no connection to the writers.
//!
//! The store checks nothing it is given; whoever writes has checked it.

use std::{
    fmt,
    ops::{Range, RangeInclusive},
    sync::Arc,
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use committable::{Commitment, Committable};
use espresso_types::{NamespaceId, SeqTypes, Transaction};
use hotshot_types::{
    data::{BlockNumber, VidCommon},
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
    traits::block_contents::BlockHeader,
};
use store_api::{
    BlockState, Bounds, HeightTotals, Item, Lookup, Missing, Order, Part, Parts, PayloadIndex,
    PayloadInfo, RANGE_BYTES, RANGE_LIMIT, RangeTotals, Record, TRANSACTION_PLACES_LIMIT,
    TableSize, TransactionPlace, TransactionRank,
    encoding::{Stored, decode, encode},
};
use tokio::sync::watch;

use self::backend::{Backend, Limit, Row};

mod backend;
mod mem;

#[cfg(feature = "postgres")]
mod postgres;
#[cfg(any(feature = "postgres", feature = "sqlite"))]
mod sql;
#[cfg(feature = "sqlite")]
mod sqlite;

#[cfg(test)]
pub(crate) mod conformance;

/// Where an answer of [`ChainStore::items`] or [`ChainStore::records`] ends.
const RANGE: Limit = Limit {
    heights: RANGE_LIMIT,
    bytes: RANGE_BYTES,
};

/// The record of the chain, in memory, in Postgres or in SQLite.
///
/// Clones share it.
#[derive(Clone)]
pub struct ChainStore {
    backend: Arc<dyn Backend>,
}

impl fmt::Debug for ChainStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChainStore").finish_non_exhaustive()
    }
}

impl ChainStore {
    /// A store in memory.
    ///
    /// It is for tests, and for a single process that keeps nothing across restarts.
    pub fn memory() -> Self {
        Self {
            backend: Arc::new(mem::Mem::default()),
        }
    }

    /// A store in the tables `chain_*` of the Postgres database of `pool`.
    ///
    /// This creates the tables if they do not exist yet. Several processes can share them. The
    /// store holds one of the pool's connections for as long as it lives, to listen for the writes
    /// of the others, so the pool needs at least one more for everything else.
    #[cfg(feature = "postgres")]
    pub async fn postgres(pool: sqlx::PgPool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(postgres::Postgres::new(pool).await?),
        })
    }

    /// A store in the tables `chain_*` of the SQLite database of `pool`; see
    /// [`crate::sqlite::pool`].
    ///
    /// This creates the tables if they do not exist yet. Only this store and its clones may use
    /// them: open it once per database, and clone it.
    #[cfg(feature = "sqlite")]
    pub async fn sqlite(pool: sqlx::SqlitePool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(sqlite::Sqlite::new(pool).await?),
        })
    }

    /// Stores `item` with `parts`.
    ///
    /// An item or part already stored is kept, so a write fills only what is missing. Heights the
    /// store has pruned are not written. The proposal is stored without its payload.
    pub async fn save(&self, item: &Item, parts: &Parts) -> anyhow::Result<()> {
        let header = item.proposal.block_header();
        let mut proposal = item.proposal.clone();
        proposal.unfill_block_payload();
        let row = Row {
            block_hash: item.proposal.commit(),
            header: header.commit(),
            payload: item.proposal.payload_commitment(),
            time: header.timestamp(),
            item: encode(&Item {
                proposal,
                cert1: item.cert1.clone(),
            })?,
        };
        self.backend
            .put(item.height(), Some(row), encoded(parts)?)
            .await
    }

    /// Stores `parts` of `height`, each unless the height has it or is pruned.
    pub async fn save_parts(&self, height: BlockNumber, parts: &Parts) -> anyhow::Result<()> {
        self.backend.put(height, None, encoded(parts)?).await
    }

    /// The item of `height`, whose proposal has no payload.
    pub async fn item(&self, height: BlockNumber) -> anyhow::Result<Option<Item>> {
        match self.backend.read(height, &[]).await? {
            Some((item, _)) => Ok(Some(decode(&item)?)),
            None => Ok(None),
        }
    }

    /// The items of the heights in `heights` that have one, whose proposals have no payload, in
    /// height order.
    ///
    /// The answer holds the first item of the range, if there is one, and ends after
    /// [`RANGE_LIMIT`] items or with the item that brings their bytes to [`RANGE_BYTES`].
    pub async fn items(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Item>> {
        let reads = self.backend.read_range(heights, &[], RANGE).await?;
        reads.iter().map(|read| decode(&read.item)).collect()
    }

    /// The VID common data of `height`.
    pub async fn vid_common(&self, height: BlockNumber) -> anyhow::Result<Option<VidCommon>> {
        self.decoded_part(height, Part::VidCommon).await
    }

    /// The `Certificate2` that decided the block of `height` directly, if one did.
    pub async fn cert2(
        &self,
        height: BlockNumber,
    ) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
        self.decoded_part(height, Part::Cert2).await
    }

    /// The light client state certificate of the epoch whose root is `height`.
    pub async fn state_cert(
        &self,
        height: BlockNumber,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        self.decoded_part(height, Part::StateCert).await
    }

    /// The state after the block of `height`, as consensus sent it with the block.
    pub async fn state(&self, height: BlockNumber) -> anyhow::Result<Option<BlockState>> {
        self.decoded_part(height, Part::State).await
    }

    /// The item and parts of `height` as the store encodes them.
    ///
    /// A record is meant for passing on to another store unchanged. It leaves out the payload
    /// index, the state and [`Part::PayloadStored`]; see [`Part`].
    pub async fn record(&self, height: BlockNumber) -> anyhow::Result<Option<Record>> {
        let Some((item, parts)) = self.backend.read(height, &RECORD).await? else {
            return Ok(None);
        };
        Ok(Some(Record {
            height,
            item,
            parts,
        }))
    }

    /// The records of the heights in `heights` that have an item, in height order.
    ///
    /// Each is as [`ChainStore::record`] reads it, and the answer ends as one of
    /// [`ChainStore::items`] does, counting the bytes of the parts too.
    pub async fn records(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Record>> {
        let reads = self.backend.read_range(heights, &RECORD, RANGE).await?;
        let records = reads.into_iter().map(|read| Record {
            height: read.height,
            item: read.item,
            parts: read.parts,
        });
        Ok(records.collect())
    }

    /// The height that `lookup` finds.
    pub async fn height_of(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>> {
        self.backend.find(lookup).await
    }

    /// The first height the store keeps and the newest height it has an item of.
    ///
    /// Both are read together, so the newest is never before the floor.
    pub async fn bounds(&self) -> anyhow::Result<Bounds> {
        self.backend.bounds().await
    }

    /// Up to `limit` ranges of heights in `within` that miss `what`, in `order`.
    ///
    /// Heights before the floor miss nothing, and no height from the newest item on misses an
    /// item. A range spans heights next to each other that miss `what`, cut to `within`. For the
    /// next page, `within` starts at the end of the last range returned, or ends at its start if
    /// the newest come first.
    ///
    /// The search skips the heights from the floor on that are known to miss nothing, so it is
    /// quick for what every height gets. For [`Part::Cert2`] and [`Part::StateCert`], which most
    /// heights never get, it reads every height in `within`.
    pub async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>> {
        self.backend.missing(what, within, limit, order).await
    }

    /// Looks up a transaction by its hash.
    ///
    /// If several blocks hold the same transaction, it returns the earliest. Only heights with both
    /// an item and a payload index are searched.
    pub async fn find_transaction(
        &self,
        hash: &Commitment<Transaction>,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        self.backend.find_transaction(*hash).await
    }

    /// Where the transaction at `position` of `height` is, in block order from 0.
    ///
    /// `None` if the height has no item or payload index, or fewer transactions.
    pub async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        self.backend.transaction_at(height, position).await
    }

    /// The places of the transactions of `height` from position `from` on, in block order, those
    /// of `namespace` only if given; at most `limit`, and at most [`TRANSACTION_PLACES_LIMIT`].
    ///
    /// Empty if the height has no item or payload index.
    pub async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let limit = limit.min(TRANSACTION_PLACES_LIMIT);
        self.backend
            .transaction_places(height, namespace, from, limit)
            .await
    }

    /// The places of the transactions ranked at or before `at`, or of all if `None`, latest
    /// first; those of `namespace` only if given; at most `limit`, and at most
    /// [`TRANSACTION_PLACES_LIMIT`].
    ///
    /// Only heights with both an item and a payload index are searched.
    pub async fn transactions_before(
        &self,
        at: Option<TransactionRank>,
        namespace: Option<NamespaceId>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let limit = limit.min(TRANSACTION_PLACES_LIMIT);
        self.backend.transactions_before(at, namespace, limit).await
    }

    /// The places of the transaction `hash` in every stored block that holds it, latest first in
    /// the order of their rank; at most `limit`, and at most [`TRANSACTION_PLACES_LIMIT`].
    ///
    /// Only heights with both an item and a payload index are searched.
    pub async fn transactions_with_hash(
        &self,
        hash: &Commitment<Transaction>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let limit = limit.min(TRANSACTION_PLACES_LIMIT);
        self.backend.transactions_with_hash(*hash, limit).await
    }

    /// The transactions and payload bytes of each namespace of `height`.
    ///
    /// `None` if the height has no item or payload index.
    pub async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>> {
        self.backend.height_totals(height).await
    }

    /// The transactions and payload bytes of the heights in `heights`.
    ///
    /// Only heights with both an item and a payload index count, and of those only the transactions
    /// and bytes of `namespace`, if given. Heights whose payload the store refused to index count
    /// apart, whatever the namespace.
    pub async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals> {
        self.backend.totals(heights, namespace).await
    }

    /// Stores what the store holds of the payload of `height`, in one commit.
    ///
    /// Each part is kept if the height has it already. `stored` is [`Part::PayloadStored`].
    pub(crate) async fn save_payload_parts(
        &self,
        height: BlockNumber,
        info: Option<&PayloadInfo>,
        index: Option<&PayloadIndex>,
        stored: bool,
    ) -> anyhow::Result<()> {
        let mut parts = Vec::new();
        if let Some(info) = info {
            parts.push((Part::PayloadInfo, encode(info)?));
        }
        if let Some(index) = index {
            parts.push((Part::Index, encode(index)?));
        }
        if stored {
            parts.push((Part::PayloadStored, Bytes::new()));
        }
        if parts.is_empty() {
            return Ok(());
        }
        self.backend.put(height, None, parts).await
    }

    /// Deletes everything before `height` and stops accepting writes there.
    pub async fn prune_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        self.backend.prune_below(height).await
    }

    /// Forgets the heights whose blocks are older than `retention`.
    ///
    /// The newest `keep` heights are never forgotten.
    pub async fn prune(&self, retention: Duration, keep: u64) -> anyhow::Result<()> {
        let cutoff = SystemTime::now()
            .checked_sub(retention)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let bounds = self.backend.bounds().await?;
        let (Some(newest), Some(old)) = (
            bounds.newest,
            self.backend.find(&Lookup::Before(cutoff)).await?,
        ) else {
            return Ok(());
        };
        let below = BlockNumber::new((*old + 1).min((*newest + 1).saturating_sub(keep)));
        // Also when the floor stays, to delete what an earlier prune cut short left.
        self.backend.prune_below(below).await
    }

    /// A value that changes after every committed write that changed something.
    ///
    /// Writes by any writer count. A reader waiting for a height looks again whenever it changes.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.backend.changes()
    }

    /// Takes or renews the lease `name` for `holder` for `ttl`, and says whether `holder` holds
    /// it now; see [`Store::lease`](store_api::Store::lease).
    pub async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool> {
        self.backend.lease(name, holder, ttl).await
    }

    /// The tables of the chain's database, with those of the stores sharing it; see
    /// [`Store::table_sizes`](store_api::Store::table_sizes).
    pub async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        self.backend.table_sizes().await
    }

    async fn decoded_part<T: Stored>(
        &self,
        height: BlockNumber,
        part: Part,
    ) -> anyhow::Result<Option<T>> {
        let read = self.backend.read(height, &[part]).await?;
        match read.and_then(|(_, mut parts)| parts.pop()) {
            Some((_, bytes)) => Ok(Some(decode(&bytes)?)),
            None => Ok(None),
        }
    }
}

/// The parts of a record; see [`Part`] for those it leaves out.
const RECORD: [Part; 5] = [
    Part::VidCommon,
    Part::Cert2,
    Part::StateCert,
    Part::CertsKnown,
    Part::PayloadInfo,
];

/// `parts` as a backend stores them.
fn encoded(parts: &Parts) -> anyhow::Result<Vec<(Part, Bytes)>> {
    let mut encoded = Vec::new();
    if let Some(common) = &parts.vid_common {
        encoded.push((Part::VidCommon, encode(common)?));
    }
    if let Some(cert2) = &parts.cert2 {
        encoded.push((Part::Cert2, encode(cert2)?));
    }
    if let Some(cert) = &parts.state_cert {
        encoded.push((Part::StateCert, encode(cert)?));
    }
    if parts.certs_known {
        encoded.push((Part::CertsKnown, Bytes::new()));
    }
    if let Some(info) = &parts.payload_info {
        encoded.push((Part::PayloadInfo, encode(info)?));
    }
    if let Some(index) = &parts.payload_index {
        encoded.push((Part::Index, encode(index)?));
    }
    if let Some(state) = &parts.state {
        encoded.push((Part::State, encode(state)?));
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use espresso_types::{Leaf2, NodeState, ValidatedState};
    use hotshot_types::simple_certificate::QuorumCertificate2;
    use store_api::{PayloadIndex, PayloadInfo, Totals};
    use versions::{NEW_PROTOCOL_VERSION, Upgrade};

    use super::*;

    async fn genesis() -> Item {
        let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
        let state = ValidatedState {
            chain_config: instance.chain_config.into(),
            ..Default::default()
        };
        let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
        Item {
            proposal: Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await,
            cert1: QuorumCertificate2::genesis(&state, &instance, upgrade).await,
        }
    }

    /// `item` as the store keeps it, without the payload of its proposal.
    fn stored(item: &Item) -> Item {
        let mut proposal = item.proposal.clone();
        proposal.unfill_block_payload();
        Item {
            proposal,
            cert1: item.cert1.clone(),
        }
    }

    #[tokio::test]
    async fn an_item_is_found_by_height_and_by_its_commitments() {
        let store = ChainStore::memory();
        let item = genesis().await;
        assert!(item.proposal.block_payload().is_some());
        store.save(&item, &Parts::default()).await.unwrap();

        let height = BlockNumber::genesis();
        assert_eq!(store.item(height).await.unwrap(), Some(stored(&item)));
        assert_eq!(store.item(height + 1).await.unwrap(), None);
        for lookup in [
            Lookup::BlockHash(item.proposal.commit()),
            Lookup::Header(item.proposal.block_header().commit()),
            Lookup::Payload(item.proposal.payload_commitment()),
        ] {
            assert_eq!(
                store.height_of(&lookup).await.unwrap(),
                Some(height),
                "{lookup:?}"
            );
        }
    }

    /// A record decodes to the item and parts as stored.
    ///
    /// The payload index is not read back, but the transaction lookup and the totals use it.
    #[tokio::test]
    async fn a_record_decodes_to_what_was_stored() {
        let store = ChainStore::memory();
        let item = genesis().await;
        let info = PayloadInfo {
            blake3: [1; 32],
            size: 9,
            num_transactions: 1,
        };
        let total = Totals {
            transactions: 1,
            bytes: 9,
        };
        let index = PayloadIndex {
            transactions: vec![Commitment::from_raw([2; 32])],
            namespaces: vec![(NamespaceId(5), total)],
            total,
            refused: None,
            ranges: vec![Range { start: 0, end: 9 }],
        };
        let parts = Parts {
            payload_info: Some(info),
            payload_index: Some(index.clone()),
            certs_known: true,
            ..Default::default()
        };
        store.save(&item, &parts).await.unwrap();

        let height = BlockNumber::genesis();
        let record = store.record(height).await.unwrap().unwrap();
        assert_eq!(record.item().unwrap(), stored(&item));
        assert_eq!(
            record.parts().unwrap(),
            Parts {
                payload_index: None,
                ..parts
            }
        );
        assert_eq!(store.record(height + 1).await.unwrap(), None);
        let found = store.find_transaction(&index.transactions[0]).await;
        let found = found.unwrap().unwrap();
        assert_eq!((found.height, found.position), (height, 0));
        let totals = store.totals(height..=height, Some(NamespaceId(5)));
        assert_eq!(totals.await.unwrap().totals, total);
    }

    /// Heights older than the retention go, but never the newest `keep`.
    #[tokio::test]
    async fn prunes_old_heights_but_keeps_the_newest() {
        let mem = Arc::new(mem::Mem::default());
        let store = ChainStore {
            backend: mem.clone(),
        };
        // Their blocks are from the first seconds after the epoch.
        for height in 0..6 {
            mem.put(
                BlockNumber::new(height),
                Some(conformance::row(height, 0)),
                Vec::new(),
            )
            .await
            .unwrap();
        }
        let retention = Duration::from_secs(60);
        store.prune(retention, 2).await.unwrap();
        assert_eq!(store.bounds().await.unwrap().floor, BlockNumber::new(4));
        assert_eq!(store.item(BlockNumber::new(3)).await.unwrap(), None);

        store.prune(retention, 0).await.unwrap();
        assert_eq!(store.bounds().await.unwrap().floor, BlockNumber::new(6));
        assert_eq!(store.bounds().await.unwrap().newest, None);

        // A block from now is kept.
        let mut recent = conformance::row(6, 0);
        recent.time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        mem.put(BlockNumber::new(6), Some(recent), Vec::new())
            .await
            .unwrap();
        store.prune(retention, 0).await.unwrap();
        assert_eq!(
            store.bounds().await.unwrap().newest,
            Some(BlockNumber::new(6))
        );
    }
}
