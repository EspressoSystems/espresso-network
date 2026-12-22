//! The store in the same process.

use std::{
    fmt,
    ops::{Range, RangeInclusive},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{
    ChainConfig, NamespaceId, NsTable, SeqTypes, Transaction,
    traits::StakeTuple,
    v0_3::{EventKey, StakeTableEvent},
};
use futures::{
    Stream, StreamExt,
    stream::{self, BoxStream},
};
use hotshot_types::{
    PeerConfig,
    data::{BlockNumber, EpochNumber, VidCommitment, VidCommon},
    drb::DrbInput,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
};
use membership::{Checkpoint, EpochMembership, MembershipStore, StakeEvents};
use store_api::{
    BlockState, Bounds, FeeBalances, HeightTotals, Item, Lookup, Missing, Order, Parts,
    PayloadSource, PayloadStatus, RangeTotals, Record, RewardWrite, StateRow, Store, StoredRewards,
    TableSize, TransactionPlace, TransactionRank,
};

use crate::{
    chain::ChainStore, epochs::EpochStore, payload::PayloadStore, state::StateStore, with_causes,
};

/// How often [`LocalStore::keep_pruned`] prunes.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// The fewest heights [`LocalStore::keep_pruned`] keeps, however old.
///
/// The API services resume from snapshots of the chain's state some heights back, and consensus
/// nodes catch up from its recent heights. Both need the heights to still be there, also after the
/// chain or the store stood still.
const MIN_KEEP_HEIGHTS: u64 = 1024;

/// The stores of a deployment in this process.
///
/// Clones share them.
#[derive(Clone)]
pub struct LocalStore {
    chain: ChainStore,
    payloads: PayloadStore,
    epochs: EpochStore,
    membership: MembershipStore,
    states: StateStore,
}

impl LocalStore {
    /// The store over `payloads`, the chain they are the payloads of, `epochs`, `membership` and
    /// `states`.
    pub fn new(
        payloads: PayloadStore,
        epochs: EpochStore,
        membership: MembershipStore,
        states: StateStore,
    ) -> Self {
        Self {
            chain: payloads.chain().clone(),
            payloads,
            epochs,
            membership,
            states,
        }
    }

    /// Makes the payload `commitment` of `size` bytes, which `chunks` gives in order, durable,
    /// staged if the payload store stages; see [`PayloadStore::hold`].
    pub async fn hold_payload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        size: u64,
        chunks: impl Stream<Item = anyhow::Result<Bytes>>,
    ) -> anyhow::Result<()> {
        self.payloads.hold(commitment, ns_table, size, chunks).await
    }

    /// Joins the service records of `epoch` that consensus sent with those stored.
    ///
    /// Each is an encoded `SignedServiceRecord`; of each validator, the records with its highest
    /// sequence number are kept. The records of old epochs go.
    pub async fn save_service_records(
        &self,
        epoch: EpochNumber,
        records: Vec<Bytes>,
    ) -> anyhow::Result<()> {
        self.epochs.save_service_records(epoch, records).await
    }

    /// Prunes what is older than `retention` every [`PRUNE_INTERVAL`], for as long as it runs.
    ///
    /// It never prunes the newest heights; see [`Self::prune`]. A prune that fails is logged, and
    /// tried again.
    pub async fn keep_pruned(&self, retention: Duration) -> ! {
        loop {
            match self.prune(retention, MIN_KEEP_HEIGHTS).await {
                Ok(0) => {},
                Ok(expired) => tracing::info!(expired, "deleted expired payloads"),
                Err(err) => tracing::warn!(err = %with_causes(&err), "pruning failed"),
            }
            tokio::time::sleep(PRUNE_INTERVAL).await;
        }
    }

    /// Forgets the heights whose blocks are older than `retention`, but never the newest `keep`,
    /// with the state after them, and the payloads no kept block has that were last in use before
    /// `retention`.
    ///
    /// Returns how many payloads it deleted.
    pub async fn prune(&self, retention: Duration, keep: u64) -> anyhow::Result<usize> {
        self.chain.prune(retention, keep).await?;
        let floor = self.chain.bounds().await?.floor;
        self.states.prune_below(floor).await?;
        let unused_since = SystemTime::now()
            .checked_sub(retention)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        self.payloads.prune(unused_since).await
    }
}

impl fmt::Debug for LocalStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalStore").finish_non_exhaustive()
    }
}

#[async_trait]
impl Store for LocalStore {
    async fn changes(&self) -> anyhow::Result<BoxStream<'static, ()>> {
        let mut changes = self.chain.changes();
        changes.mark_changed();
        let changes = stream::unfold(changes, |mut changes| async move {
            changes.changed().await.ok()?;
            Some(((), changes))
        });
        Ok(changes.boxed())
    }

    async fn bounds(&self) -> anyhow::Result<Bounds> {
        self.chain.bounds().await
    }

    async fn item(&self, height: BlockNumber) -> anyhow::Result<Option<Item>> {
        self.chain.item(height).await
    }

    async fn items(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Item>> {
        self.chain.items(heights).await
    }

    async fn vid_common(&self, height: BlockNumber) -> anyhow::Result<Option<VidCommon>> {
        self.chain.vid_common(height).await
    }

    async fn cert2(&self, height: BlockNumber) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
        self.chain.cert2(height).await
    }

    async fn state_cert(
        &self,
        height: BlockNumber,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        self.chain.state_cert(height).await
    }

    async fn state(&self, height: BlockNumber) -> anyhow::Result<Option<BlockState>> {
        self.chain.state(height).await
    }

    async fn record(&self, height: BlockNumber) -> anyhow::Result<Option<Record>> {
        self.chain.record(height).await
    }

    async fn records(&self, heights: Range<BlockNumber>) -> anyhow::Result<Vec<Record>> {
        self.chain.records(heights).await
    }

    async fn height_of(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>> {
        self.chain.height_of(lookup).await
    }

    async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>> {
        self.chain.missing(what, within, limit, order).await
    }

    async fn find_transaction(
        &self,
        hash: &Commitment<Transaction>,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        self.chain.find_transaction(hash).await
    }

    async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        self.chain.transaction_at(height, position).await
    }

    async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        self.chain
            .transaction_places(height, namespace, from, limit)
            .await
    }

    async fn transactions_before(
        &self,
        at: Option<TransactionRank>,
        namespace: Option<NamespaceId>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        self.chain.transactions_before(at, namespace, limit).await
    }

    async fn transactions_with_hash(
        &self,
        hash: &Commitment<Transaction>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        self.chain.transactions_with_hash(hash, limit).await
    }

    async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>> {
        self.chain.height_totals(height).await
    }

    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals> {
        self.chain.totals(heights, namespace).await
    }

    async fn membership(&self, epoch: EpochNumber) -> anyhow::Result<EpochMembership> {
        self.membership.membership(epoch).await
    }

    async fn memberships(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, EpochMembership)>> {
        self.membership.memberships(before, limit).await
    }

    async fn stakes(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, StakeTuple)>> {
        self.membership.stakes(before, limit).await
    }

    async fn events(&self, from: EventKey, to: u64, limit: usize) -> anyhow::Result<StakeEvents> {
        self.membership.events(from, to, limit).await
    }

    async fn checkpoint(&self) -> anyhow::Result<Option<Checkpoint>> {
        self.membership.checkpoint().await
    }

    async fn drb_input(&self, epoch: u64) -> anyhow::Result<Option<DrbInput>> {
        self.membership.drb_input(epoch).await
    }

    async fn payload(
        &self,
        commitment: &VidCommitment,
        range: Option<Range<u64>>,
    ) -> anyhow::Result<Option<PayloadSource>> {
        self.payloads.read(commitment, range).await
    }

    async fn payload_status(&self, commitment: &VidCommitment) -> anyhow::Result<PayloadStatus> {
        self.payloads.status(commitment).await
    }

    async fn stake_table(
        &self,
        epoch: EpochNumber,
    ) -> anyhow::Result<Option<Vec<PeerConfig<SeqTypes>>>> {
        self.epochs.stake_table(epoch).await
    }

    async fn service_records(
        &self,
        epoch: Option<EpochNumber>,
    ) -> anyhow::Result<Option<(EpochNumber, Vec<Bytes>)>> {
        self.epochs.service_records(epoch).await
    }

    async fn state_row(&self, height: BlockNumber) -> anyhow::Result<Option<StateRow>> {
        self.states.row(height).await
    }

    async fn newest_state_row(&self) -> anyhow::Result<Option<(BlockNumber, StateRow)>> {
        self.states.newest_row().await
    }

    async fn reward_balances(&self, height: BlockNumber) -> anyhow::Result<Option<StoredRewards>> {
        self.states.reward_balances(height).await
    }

    async fn chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<Option<ChainConfig>> {
        self.states.chain_config(commitment).await
    }

    async fn fee_balances(&self) -> anyhow::Result<Option<FeeBalances>> {
        self.states.fee_balances().await
    }

    async fn save_state_row(
        &self,
        height: BlockNumber,
        row: &StateRow,
        rewards: Option<&RewardWrite>,
    ) -> anyhow::Result<()> {
        self.states.save_row(height, row, rewards).await
    }

    async fn save_chain_config(&self, config: &ChainConfig) -> anyhow::Result<()> {
        self.states.save_chain_config(config).await
    }

    async fn save_fee_balances(&self, balances: &FeeBalances) -> anyhow::Result<()> {
        self.states.save_fee_balances(balances).await
    }

    async fn save_block(&self, item: &Item, parts: &Parts) -> anyhow::Result<()> {
        let commitment = item.proposal.payload_commitment();
        self.payloads.use_payload(&commitment).await?;
        self.chain.save(item, parts).await?;
        self.payloads.describe(item.height(), &commitment).await
    }

    async fn save_parts(&self, height: BlockNumber, parts: &Parts) -> anyhow::Result<()> {
        self.chain.save_parts(height, parts).await
    }

    async fn save_payload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        self.payloads.upload(commitment, ns_table, payload).await
    }

    async fn save_membership(
        &self,
        epoch: EpochNumber,
        update: EpochMembership,
    ) -> anyhow::Result<()> {
        self.membership.save(epoch, update).await
    }

    async fn save_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        self.membership.save_events(l1_finalized, events).await
    }

    async fn save_drb_input(&self, input: DrbInput) -> anyhow::Result<()> {
        self.membership.save_drb_input(input).await
    }

    async fn save_stake_table(
        &self,
        epoch: EpochNumber,
        table: &[PeerConfig<SeqTypes>],
    ) -> anyhow::Result<()> {
        self.epochs.save_stake_table(epoch, table).await
    }

    async fn save_checkpoint(
        &self,
        expected: Option<EpochNumber>,
        checkpoint: &Checkpoint,
    ) -> anyhow::Result<()> {
        self.membership.save_checkpoint(expected, checkpoint).await
    }

    async fn forget_epochs_before(&self, epoch: EpochNumber) -> anyhow::Result<()> {
        self.epochs.forget_stake_tables_before(epoch).await?;
        self.membership.forget_before(epoch).await
    }

    async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool> {
        self.chain.lease(name, holder, ttl).await
    }

    async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        self.chain.table_sizes().await
    }
}
