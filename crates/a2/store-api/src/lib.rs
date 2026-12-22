//! What an API service reads from and writes to its deployment's store.
//!
//! The API services never reach the store's databases. They read and write the chain and the
//! membership through a [`Store`]. A store service implements it over the databases and serves it;
//! [`RemoteStore`] is a client of a store service. The store services own how the data is kept:
//! the tables, and which writes commit together.
//!
//! The chain is kept per block height: an [`Item`], the proposal of the block and the certificate
//! that certifies it, and apart from it the [`Parts`], which can come later. A [`Record`] carries
//! them in the store's own [`encoding`], so that it can be passed on to another store unchanged.
//! Payloads are kept apart from the heights, by their VID commitment, since blocks share them and
//! a payload arrives before its block is decided.
//!
//! The store services also keep what consensus sends besides the chain: the stake table of each
//! epoch and the service records the validators signed. And they keep the [`state`] after each
//! height, which an API service makes from what consensus sent with each block.
//!
//! The proto in `proto/espresso/store/v1/` also declares what the store does not serve yet:
//! clearing the stake tables. That comes with its callers, and a store service answers it as
//! unimplemented until then.

use std::{
    fmt,
    ops::{Range, RangeInclusive},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{
    ChainConfig, NamespaceId, NsTable, SeqTypes, Transaction,
    traits::StakeTuple,
    v0_3::{EventKey, StakeTableEvent},
};
use futures::stream::BoxStream;
use hotshot_types::{
    PeerConfig,
    data::{BlockNumber, EpochNumber, VidCommitment, VidCommon},
    drb::DrbInput,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
};
pub use membership::{Checkpoint, CheckpointMoved, EpochMembership, StakeEvents};

pub use crate::{
    chain::{
        BlockState, BlocksFrontier, Bounds, HeightTotals, IndexRefusal, Item, Lookup, Missing,
        Order, Part, Parts, PayloadIndex, PayloadInfo, PayloadSource, PayloadStatus, RangeTotals,
        Record, TableSize, Totals, TransactionLocation, TransactionPlace, TransactionRank,
    },
    remote::{DEFAULT_RETRIES, RemoteStore},
    state::{FeeBalances, RewardBalances, RewardWrite, StateRow, StoredRewards},
};

/// The most transaction places one [`Store::transaction_places`] answer holds.
pub const TRANSACTION_PLACES_LIMIT: usize = 10_000;

/// The most items one [`Store::items`] or [`Store::records`] answer holds.
pub const RANGE_LIMIT: u64 = 500;

/// About the most bytes of items and parts one [`Store::items`] or [`Store::records`] answer
/// holds: it ends with the item that reaches them.
pub const RANGE_BYTES: u64 = 8 * 1024 * 1024;

mod chain;
pub mod encoding;
mod remote;
pub mod state;
pub mod wire;

/// Code generated from the proto definition.
pub mod proto {
    tonic::include_proto!("espresso.store.v1");
}

/// A deployment's store of the chain and of the membership.
///
/// The store checks nothing of the chain it is given; whoever writes has checked it.
#[async_trait]
pub trait Store: fmt::Debug + Send + Sync + 'static {
    /// An element at once, and again after committed changes to the chain.
    ///
    /// Several changes may come as one element. Changes by any writer count. A reader reads again
    /// what it follows whenever an element comes. The stream ends if the store can no longer be
    /// followed. Changes may have been missed then, and the reader asks again.
    async fn changes(&self) -> anyhow::Result<BoxStream<'static, ()>>;

    /// The first height the store keeps and the newest height it has an item of.
    ///
    /// Both are read together, so the newest is never before the floor.
    async fn bounds(&self) -> anyhow::Result<Bounds>;

    /// The item of `height`, whose proposal has no payload.
    async fn item(&self, height: BlockNumber) -> anyhow::Result<Option<Item>>;

    /// The items of the heights in `heights` that have one, whose proposals have no payload, in
    /// height order.
    ///
    /// The answer holds the first item of the range, if there is one, and ends after
    /// [`RANGE_LIMIT`] items or with the item that brings their bytes to [`RANGE_BYTES`]. A reader
    /// asks again from the height after the last item for the rest.
    async fn items(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Item>>;

    /// The VID common data of `height`.
    async fn vid_common(&self, height: BlockNumber) -> anyhow::Result<Option<VidCommon>>;

    /// The `Certificate2` that decided the block of `height` directly, if one did.
    async fn cert2(&self, height: BlockNumber) -> anyhow::Result<Option<Certificate2<SeqTypes>>>;

    /// The light client state certificate of the epoch whose root is `height`.
    async fn state_cert(
        &self,
        height: BlockNumber,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>>;

    /// The state after the block of `height`, as consensus sent it with the block.
    async fn state(&self, height: BlockNumber) -> anyhow::Result<Option<BlockState>>;

    /// The item and parts of `height` in the store's own encoding.
    ///
    /// A record is meant for passing on to another store unchanged. It leaves out the payload
    /// index, the state and [`Part::PayloadStored`]; see [`Part`].
    async fn record(&self, height: BlockNumber) -> anyhow::Result<Option<Record>>;

    /// The records of the heights in `heights` that have an item, in height order.
    ///
    /// Each is as [`Store::record`] reads it, and the answer ends as one of [`Store::items`] does,
    /// counting the bytes of the parts too.
    async fn records(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Record>>;

    /// The height that `lookup` finds.
    async fn height_of(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>>;

    /// Up to `limit` ranges of heights in `within` that miss `what`, in `order`.
    ///
    /// Heights before the floor miss nothing, and no height from the newest item on misses an
    /// item. A range spans heights next to each other that miss `what`, cut to `within`. For the
    /// next page, `within` starts at the end of the last range returned, or ends at its start if
    /// the newest come first.
    ///
    /// The search skips the heights that are known to miss nothing, so it is quick for what every
    /// height gets. For [`Part::Cert2`] and [`Part::StateCert`], which most heights never get, it
    /// reads every height in `within`.
    async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>>;

    /// Where the transaction `hash` is.
    ///
    /// If several blocks hold the same transaction, this is the earliest. Only heights with both
    /// an item and a payload index are searched.
    async fn find_transaction(
        &self,
        hash: &Commitment<Transaction>,
    ) -> anyhow::Result<Option<TransactionPlace>>;

    /// Where the transaction at `position` of `height` is, in block order from 0; `None` if the
    /// height has no item or payload index, or fewer transactions.
    async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>>;

    /// The places of the transactions of `height` from position `from` on, in block order, those
    /// of `namespace` only if given; at most `limit`, and at most [`TRANSACTION_PLACES_LIMIT`].
    ///
    /// Empty if the height has no item or payload index.
    async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>>;

    /// The places of the transactions ranked at or before `at`, or of all if `None`, in the order
    /// of their [`TransactionRank`], latest first; those of `namespace` only if given; at most
    /// `limit`, and at most [`TRANSACTION_PLACES_LIMIT`].
    ///
    /// Only heights with both an item and a payload index are searched.
    async fn transactions_before(
        &self,
        at: Option<TransactionRank>,
        namespace: Option<NamespaceId>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>>;

    /// The places of the transaction `hash` in every stored block that holds it, in the order of
    /// their [`TransactionRank`], latest first; at most `limit`, and at most
    /// [`TRANSACTION_PLACES_LIMIT`].
    ///
    /// Only heights with both an item and a payload index are searched.
    async fn transactions_with_hash(
        &self,
        hash: &Commitment<Transaction>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>>;

    /// The transactions and payload bytes of each namespace of `height`; `None` if the height has
    /// no item or payload index.
    async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>>;

    /// The transactions and payload bytes of the heights in `heights`.
    ///
    /// Only heights with both an item and a payload index count, and of those only the
    /// transactions and bytes of `namespace`, if given. Heights whose payload the store refused to
    /// index are counted apart, whatever the namespace.
    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals>;

    /// What the store keeps of `epoch`.
    ///
    /// A store may keep only the latest epochs; see [`Store::save_membership`].
    async fn membership(&self, epoch: EpochNumber) -> anyhow::Result<EpochMembership>;

    /// What the store keeps of the latest `limit` epochs before `before`, latest first.
    ///
    /// Without `before`, of the latest `limit` epochs. Only epochs the store keeps anything of
    /// count. The next page starts before the last epoch returned.
    async fn memberships(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, EpochMembership)>>;

    /// The stake tables of the latest `limit` epochs before `before`, latest first.
    ///
    /// Without `before`, of the latest `limit` epochs the store keeps a stake table of.
    async fn stakes(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, StakeTuple)>>;

    /// The first `limit` L1 stake-table events from `from` on, up to L1 block `to`.
    ///
    /// The events of block `to` count. They come in L1 order, with the L1 block up to which the
    /// store holds every event. The next page starts after the last event returned.
    async fn events(&self, from: EventKey, to: u64, limit: usize) -> anyhow::Result<StakeEvents>;

    /// The checkpoint the store holds in place of the events up to its L1 block, if any.
    async fn checkpoint(&self) -> anyhow::Result<Option<Checkpoint>>;

    /// The progress of the DRB computation of `epoch`.
    async fn drb_input(&self, epoch: u64) -> anyhow::Result<Option<DrbInput>>;

    /// The payload whose VID commitment is `commitment`, or the bytes in `range` of it.
    ///
    /// The range is cut to the payload. `None` until the payload is in the store's object store,
    /// which [`PayloadStatus::stored`] tells. The payload's block need not be decided.
    async fn payload(
        &self,
        commitment: &VidCommitment,
        range: Option<Range<u64>>,
    ) -> anyhow::Result<Option<PayloadSource>>;

    /// What the store holds of the payload whose VID commitment is `commitment`.
    async fn payload_status(&self, commitment: &VidCommitment) -> anyhow::Result<PayloadStatus>;

    /// The stake table of `epoch`, as consensus sent it.
    async fn stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<Option<Vec<PeerConfig<SeqTypes>>>>;

    /// The service records of `epoch`, or of the latest epoch with records, with that epoch.
    ///
    /// Each is an encoded `SignedServiceRecord`, exactly as signed. The store keeps only the
    /// records of the latest epochs.
    async fn service_records(
        &self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<Option<(EpochNumber, Vec<Bytes>)>>;

    /// The [`StateRow`] of the state after `height`, if the store keeps it.
    async fn state_row(&self, height: BlockNumber) -> anyhow::Result<Option<StateRow>>;

    /// The [`StateRow`] of the newest height the store keeps one of, with the height.
    async fn newest_state_row(&self) -> anyhow::Result<Option<(BlockNumber, StateRow)>>;

    /// The reward balances after `height`, unless the store keeps no copy of every balance at or
    /// before it.
    async fn reward_balances(&self, height: BlockNumber) -> anyhow::Result<Option<StoredRewards>>;

    /// The chain config whose commitment is `commitment`, from the kept rows or saved apart.
    async fn chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<Option<ChainConfig>>;

    /// The fee balances of the state.
    async fn fee_balances(&self) -> anyhow::Result<Option<FeeBalances>>;

    /// Stores `row`, the state after `height`, its chain config and `rewards`, if the height
    /// changed the reward balances. In one commit.
    ///
    /// What is already stored for the height is kept.
    async fn save_state_row(
        &self,
        height: BlockNumber,
        row: &StateRow,
        rewards: Option<&RewardWrite>,
    ) -> anyhow::Result<()>;

    /// Stores `config` apart from the rows, so that it is found by its commitment for good.
    async fn save_chain_config(&self, config: &ChainConfig) -> anyhow::Result<()>;

    /// Stores the fee balances of the state, replacing those stored.
    async fn save_fee_balances(&self, balances: &FeeBalances) -> anyhow::Result<()>;

    /// Stores `item` with `parts`.
    ///
    /// An item or part already stored is kept, so a write fills only what is missing and writers
    /// need not coordinate. The proposal is stored without its payload. Heights before the floor
    /// are not written.
    async fn save_block(&self, item: &Item, parts: &Parts) -> anyhow::Result<()>;

    /// Stores `parts` of `height`.
    ///
    /// A part the height has already is kept, and nothing is written before the floor.
    async fn save_parts(&self, height: BlockNumber, parts: &Parts) -> anyhow::Result<()>;

    /// Stores `payload`, whose VID commitment is `commitment`, in the object store.
    ///
    /// `ns_table` is the namespace table of a block with the payload, from which the store
    /// computes the payload's info and index. Every height whose block has the payload gets them,
    /// and [`Part::PayloadStored`], also one stored later. Storing a payload the store holds
    /// already does no harm.
    ///
    /// The store trusts its callers and does not check `payload` against `commitment`; a payload
    /// fetched from elsewhere must be verified first. Once stored, a payload is never replaced,
    /// so a wrong one stays.
    async fn save_payload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()>;

    /// Stores the parts `update` has of `epoch`, keeping the others, in one commit.
    ///
    /// A part `update` has replaces the one stored, but a stake table without a block reward or
    /// hash keeps those stored. With a stake table, a store that keeps only the latest epochs
    /// forgets those that fall out of them.
    async fn save_membership(
        &self,
        epoch: EpochNumber,
        update: EpochMembership,
    ) -> anyhow::Result<()>;

    /// Stores `events`, and that every event up to L1 block `l1_finalized` is stored.
    ///
    /// An event replaces one stored under the same key. The block is not lowered if the store
    /// holds events up to a later block already.
    async fn save_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()>;

    /// Stores the progress of a DRB computation.
    ///
    /// It is an error if it is older than the progress stored.
    async fn save_drb_input(&self, input: DrbInput) -> anyhow::Result<()>;

    /// Stores the stake table of `epoch`, replacing one stored.
    async fn save_stake_table(
        &self,
        epoch: EpochNumber,
        table: &[PeerConfig<SeqTypes>],
    ) -> anyhow::Result<()>;

    /// Replaces the checkpoint of epoch `expected`, or none, with `checkpoint`, and deletes the
    /// events up to its L1 block, in one commit.
    ///
    /// Fails with [`CheckpointMoved`] and changes nothing if the store holds another checkpoint,
    /// as when another writer moved it first.
    async fn save_checkpoint(
        &self,
        expected: Option<EpochNumber>,
        checkpoint: &Checkpoint,
    ) -> anyhow::Result<()>;

    /// Forgets the stake tables, and what the store keeps of the membership, of the epochs before
    /// `epoch`.
    async fn forget_epochs_before(&self, epoch: EpochNumber) -> anyhow::Result<()>;

    /// Takes or renews the lease `name` for `holder` for `ttl`, and says whether `holder` holds
    /// it now.
    ///
    /// Leases tell the processes sharing the store which of them does a piece of work. A holder
    /// holds the lease unless another holder holds it and its time has not run out; the store
    /// measures the time by its own clock. Taking a lease changes nothing readers see.
    async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool>;

    /// The tables of the store's database, largest first in Postgres and by name in SQLite.
    ///
    /// These are all the tables of the database, also those of other users of it. A store that
    /// keeps nothing in a database has none.
    async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>>;
}
