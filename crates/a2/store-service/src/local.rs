//! The store in the same process.

use std::{
    fmt,
    ops::{Range, RangeInclusive},
};

use async_trait::async_trait;
use committable::Commitment;
use espresso_types::{
    NamespaceId, SeqTypes, Transaction,
    traits::StakeTuple,
    v0_3::{EventKey, StakeTableEvent},
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use hotshot_types::{
    data::{BlockNumber, EpochNumber, VidCommon},
    drb::DrbInput,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
};
use membership::{EpochMembership, MembershipStore, StakeEvents};
use store_api::{Bounds, Item, Lookup, Missing, Order, Parts, Record, Store, Totals};

use crate::chain::ChainStore;

/// A chain store and a membership store in this process.
///
/// Clones share them.
#[derive(Clone)]
pub struct LocalStore {
    chain: ChainStore,
    membership: MembershipStore,
}

impl LocalStore {
    /// The store over `chain` and `membership`.
    pub fn new(chain: ChainStore, membership: MembershipStore) -> Self {
        Self { chain, membership }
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

    async fn save_block(&self, item: &Item, parts: &Parts) -> anyhow::Result<()> {
        self.chain.save(item, parts).await
    }

    async fn save_parts(&self, height: BlockNumber, parts: &Parts) -> anyhow::Result<()> {
        self.chain.save_parts(height, parts).await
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
