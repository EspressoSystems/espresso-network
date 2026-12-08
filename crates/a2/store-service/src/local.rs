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
    NamespaceId, NsTable, SeqTypes, Transaction,
    traits::StakeTuple,
    v0_3::{EventKey, StakeTableEvent},
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use hotshot_types::{
    PeerConfig,
    data::{BlockNumber, EpochNumber, VidCommitment, VidCommon},
    drb::DrbInput,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
};
use membership::{EpochMembership, MembershipStore, StakeEvents};
use store_api::{
    BlockState, Bounds, Item, Lookup, Missing, Order, Parts, PayloadSource, PayloadStatus, Record,
    Store, Totals,
};

use crate::{chain::ChainStore, epochs::EpochStore, payload::PayloadStore};

/// The stores of a deployment in this process.
///
/// Clones share them.
#[derive(Clone)]
pub struct LocalStore {
    chain: ChainStore,
    payloads: PayloadStore,
    epochs: EpochStore,
    membership: MembershipStore,
}

impl LocalStore {
    /// The store over `payloads`, the chain they are the payloads of, `epochs` and `membership`.
    pub fn new(payloads: PayloadStore, epochs: EpochStore, membership: MembershipStore) -> Self {
        Self {
            chain: payloads.chain().clone(),
            payloads,
            epochs,
            membership,
        }
    }

    /// Makes `payload`, whose VID commitment is `commitment`, durable, staged if the payload store
    /// stages; see [`PayloadStore::hold`].
    pub async fn hold_payload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        self.payloads.hold(commitment, ns_table, payload).await
    }

    /// Records the index of `payload`; see [`PayloadStore::index`].
    pub async fn index_payload(
        &self,
        commitment: &VidCommitment,
        ns_table: &NsTable,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        self.payloads.index(commitment, ns_table, payload).await
    }

    /// Stores the stake table of `epoch` as consensus sent it.
    pub async fn save_stake_table(
        &self,
        epoch: EpochNumber,
        table: &[PeerConfig<SeqTypes>],
    ) -> anyhow::Result<()> {
        self.epochs.save_stake_table(epoch, table).await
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

    /// Indexes the stored payloads that heights wait for and that have no index; see
    /// [`PayloadStore::index_missing`].
    pub async fn index_missing(&self) -> anyhow::Result<usize> {
        self.payloads.index_missing().await
    }

    /// Forgets the heights whose blocks are older than `retention`, but never the newest `keep`,
    /// and the payloads no kept block has that were last in use before `retention`.
    ///
    /// Returns how many payloads it deleted.
    pub async fn prune(&self, retention: Duration, keep: u64) -> anyhow::Result<usize> {
        self.chain.prune(retention, keep).await?;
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
    ) -> anyhow::Result<Option<(BlockNumber, u64)>> {
        self.chain.find_transaction(hash).await
    }

    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<Totals> {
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
        self.payloads
            .upload(commitment, ns_table, payload.clone())
            .await?;
        self.payloads.index(commitment, ns_table, payload).await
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
}
