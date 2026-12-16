//! Where a [`ChainStore`](super::ChainStore) keeps its data.
//!
//! Bytes by height, with the commitments to find them by.

use std::{
    ops::{Range, RangeInclusive},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{Header, Leaf2, NamespaceId, Transaction};
use hotshot_types::data::{BlockNumber, VidCommitment};
use store_api::{
    Bounds, HeightTotals, Lookup, Missing, Order, Part, RangeTotals, TransactionPlace,
};
use tokio::sync::watch;

/// Where a [`ChainStore`](super::ChainStore) keeps its data.
///
/// The conformance checks in the tests hold every backend to this contract.
#[async_trait]
pub(crate) trait Backend: Send + Sync + 'static {
    /// Stores the row of `height`, if given, and `parts` of it in one commit.
    ///
    /// A row or part already stored is kept, and nothing is written before the floor.
    async fn put(
        &self,
        height: BlockNumber,
        row: Option<Row>,
        parts: Vec<(Part, Bytes)>,
    ) -> anyhow::Result<()>;

    /// Deletes rows and parts before `height`, and raises the floor to it.
    async fn prune_below(&self, height: BlockNumber) -> anyhow::Result<()>;

    /// A value that changes after each committed write that changed something.
    ///
    /// Writes by any writer count.
    fn changes(&self) -> watch::Receiver<u64>;

    /// Takes or renews the lease `name` for `holder` for `ttl`, and says whether `holder` holds
    /// it now.
    ///
    /// It does unless another holder holds the lease and its time has not run out. Leases are
    /// not part of the chain, so taking one announces no change.
    async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool>;

    /// The item of `height` and those of `parts` it has, read together.
    ///
    /// The item is the encoded [`Item`](crate::Item), whose proposal has no payload. The parts come
    /// in [`Part`] order: nothing for [`Part::CertsKnown`], [`Part::Index`] and
    /// [`Part::PayloadStored`], whose presence is all they tell, and the encoded value for every
    /// other part. A height without an item reads as `None`, whatever parts it has.
    async fn read(
        &self,
        height: BlockNumber,
        parts: &[Part],
    ) -> anyhow::Result<Option<(Bytes, Vec<(Part, Bytes)>)>>;

    /// The encoded items of the heights in `heights` that have one, in height order.
    async fn items(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Bytes>>;

    /// The height that `lookup` finds.
    async fn find(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>>;

    /// The floor and the newest height with an item, read together.
    async fn bounds(&self) -> anyhow::Result<Bounds>;

    /// See [`ChainStore::missing`](super::ChainStore::missing).
    async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>>;

    /// Looks up a transaction by its hash.
    ///
    /// If several blocks hold the same transaction, it returns the earliest. Only heights with an
    /// item and a [`Part::Index`] are searched.
    async fn find_transaction(
        &self,
        hash: Commitment<Transaction>,
    ) -> anyhow::Result<Option<TransactionPlace>>;

    /// See [`ChainStore::transaction_at`](super::ChainStore::transaction_at).
    async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>>;

    /// See [`ChainStore::transaction_places`](super::ChainStore::transaction_places).
    async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>>;

    /// See [`ChainStore::height_totals`](super::ChainStore::height_totals).
    async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>>;

    /// The transactions and payload bytes of the heights in `heights`.
    ///
    /// Only those of `namespace` count, if given. The totals come from the [`Part::Index`] of the
    /// heights that have an item; a refused index counts apart, whatever the namespace.
    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals>;
}

/// An item as a backend stores it, by its height.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) block_hash: Commitment<Leaf2>,
    pub(crate) header: Commitment<Header>,
    pub(crate) payload: VidCommitment,

    /// The time of the block, in seconds since the epoch.
    pub(crate) time: u64,

    /// The encoded item.
    pub(crate) item: Bytes,
}

/// `time` in whole seconds since the epoch, rounded up.
///
/// A block time `t` in seconds is before `time` exactly if `t` is less than this. Times before the
/// epoch are 0, which no block time is less than.
pub(crate) fn seconds_up(time: SystemTime) -> u64 {
    let Ok(since) = time.duration_since(SystemTime::UNIX_EPOCH) else {
        return 0;
    };
    since
        .as_secs()
        .saturating_add(u64::from(since.subsec_nanos() > 0))
}
