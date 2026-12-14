//! Membership in a store: per epoch the stake table, the registered validators, the DRB result
//! and its progress, and the root header; and the L1 stake-table events.
//!
//! A consensus store keeps per-epoch data for the most recent [`RETAINED_EPOCHS`] epochs, so that
//! a consensus node stays small; Postgres and SQLite keep the epochs until they are told to forget
//! them. A stake table is computed from all events before its epoch, so the events are kept in
//! full, unless a [`Checkpoint`] holds the state the earlier ones build.

use std::{collections::BTreeSet, sync::Arc};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use espresso_types::{
    Header, RegisteredValidatorMap, SeqTypes, StakeTableState,
    traits::StakeTuple,
    v0_3::{EventKey, StakeTableEvent},
};
use hotshot_types::{
    data::EpochNumber,
    drb::{DrbInput, DrbResult},
    initializer::InitializerEpochInfo,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// How many of the latest epochs a consensus store keeps stake tables, DRB data and epoch roots
/// for, and how many DRB results a restarted node begins with.
pub const RETAINED_EPOCHS: u64 = espresso_types::RECENT_STAKE_TABLES_LIMIT;

/// The version of the encoding of every stored part and event, its first byte.
///
/// A store refuses values of other versions.
const FORMAT: u8 = 1;

/// What a store keeps of the membership of an epoch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EpochMembership {
    /// The validators that make up the epoch's stake table, the block reward, and the stake
    /// table's hash.
    pub stake: Option<StakeTuple>,

    /// Every validator registered on L1 then, active or not.
    pub validators: Option<RegisteredValidatorMap>,

    pub drb_result: Option<DrbResult>,

    /// The header of the epoch's root block.
    pub root: Option<Header>,
}

/// A page of the L1 stake-table events a store holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StakeEvents {
    /// The L1 block up to which the store holds every event, if it holds any.
    pub until: Option<u64>,

    /// The page's events, none after `until`, in L1 order.
    pub events: Vec<(EventKey, StakeTableEvent)>,
}

/// The stake-table state that the events up to an L1 block build, from which the events after it
/// continue.
///
/// A store that keeps only recent epochs keeps it in place of the events up to its block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Checkpoint {
    /// The epoch whose stake table the state defines.
    pub epoch: EpochNumber,

    /// The L1 block up to which the state applies the events: the `l1_finalized` block of the root
    /// of the epoch two before [`Self::epoch`].
    pub l1_block: u64,

    pub state: StakeTableState,
}

impl Checkpoint {
    pub fn new(epoch: EpochNumber, l1_block: u64, state: StakeTableState) -> Self {
        Self {
            epoch,
            l1_block,
            state,
        }
    }
}

/// The checkpoint a store holds is not the one a replacement expected: another writer moved it.
#[derive(Debug, thiserror::Error)]
#[error("the stored checkpoint is not the expected one, of epoch {expected:?}")]
pub struct CheckpointMoved {
    pub expected: Option<EpochNumber>,
}

/// Membership as a store keeps it: in a consensus store, in Postgres or in SQLite.
#[derive(Clone)]
pub struct MembershipStore {
    backend: Arc<dyn Backend>,

    /// How many of the latest epochs the store keeps, if not all.
    pub(crate) retained: Option<u64>,
}

impl MembershipStore {
    /// Membership in the tables `membership-*` of the consensus store `store`, written in batches
    /// of its own, for the latest [`RETAINED_EPOCHS`] epochs.
    pub fn kv<S: consensus_store::Store>(store: Arc<S>) -> Self {
        Self {
            backend: Arc::new(crate::kv::Kv::new(store)),
            retained: Some(RETAINED_EPOCHS),
        }
    }

    /// Membership in the tables `membership_*` of the Postgres database of `pool`.
    ///
    /// It keeps every epoch. This applies the migrations of the tables that the database lacks,
    /// and refuses a database with migrations this binary does not know.
    #[cfg(feature = "postgres")]
    pub async fn postgres(pool: sqlx::PgPool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(crate::postgres::Postgres::new(pool).await?),
            retained: None,
        })
    }

    /// Membership in the tables `membership_*` of the SQLite database of `pool`.
    ///
    /// It keeps every epoch, as [`Self::postgres`] does. Only one process may use the database;
    /// its pool should use WAL and wait for the write lock, as the deployment in one process opens
    /// it. This applies the migrations of the tables that the database lacks, and refuses a
    /// database with migrations this binary does not know.
    #[cfg(feature = "sqlite")]
    pub async fn sqlite(pool: sqlx::SqlitePool) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Arc::new(crate::sqlite::Sqlite::new(pool).await?),
            retained: None,
        })
    }

    /// What the store keeps of `epoch`.
    pub async fn membership(&self, epoch: EpochNumber) -> anyhow::Result<EpochMembership> {
        Ok(EpochMembership {
            stake: self.get_part(Part::Stake, epoch).await?,
            validators: self.get_part(Part::Validators, epoch).await?,
            drb_result: self.get_part(Part::DrbResult, epoch).await?,
            root: self.get_part(Part::Root, epoch).await?,
        })
    }

    /// What the store keeps of the latest `limit` epochs before `before` that it keeps anything
    /// of, latest first; without `before`, of the latest `limit`. The next page starts before the
    /// last epoch returned.
    pub async fn memberships(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, EpochMembership)>> {
        let mut epochs = BTreeSet::new();
        for part in [Part::Stake, Part::Validators, Part::DrbResult, Part::Root] {
            epochs.extend(self.backend.epochs(part, before, limit).await?);
        }
        let mut latest = Vec::new();
        for epoch in epochs.into_iter().rev().take(limit) {
            latest.push((epoch, self.membership(epoch).await?));
        }
        Ok(latest)
    }

    /// The stake tables of the latest `limit` epochs before `before` that the store keeps one of,
    /// latest first; without `before`, of the latest `limit`.
    pub async fn stakes(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, StakeTuple)>> {
        self.backend
            .values(Part::Stake, before, limit)
            .await?
            .into_iter()
            .map(|(epoch, value)| Ok((epoch, Part::Stake.decode(epoch, &value)?)))
            .collect()
    }

    /// The latest [`RETAINED_EPOCHS`] DRB results the store holds, oldest first, each with the
    /// root of its epoch if the store has it, for a restarted node to begin with.
    pub async fn start_epoch_info(&self) -> anyhow::Result<Vec<InitializerEpochInfo<SeqTypes>>> {
        let retained = usize::try_from(RETAINED_EPOCHS).unwrap_or(usize::MAX);
        let results = self.backend.values(Part::DrbResult, None, retained).await?;
        let mut info = Vec::new();
        for (epoch, value) in results.into_iter().rev() {
            info.push(InitializerEpochInfo {
                epoch,
                drb_result: Part::DrbResult.decode(epoch, &value)?,
                block_header: self.get_part(Part::Root, epoch).await?,
            });
        }
        Ok(info)
    }

    /// Stores the parts `update` has of `epoch`, keeping the others, in one commit. A stake table
    /// without a block reward or hash keeps those stored. With a stake table, a store that keeps
    /// only the latest epochs forgets those that fall out of them.
    pub async fn save(&self, epoch: EpochNumber, update: EpochMembership) -> anyhow::Result<()> {
        let mut writes = Vec::new();
        if let Some(stake) = update.stake {
            writes.push(Write::Stake(epoch, stake));
            if let Some(oldest) = self.retained.and_then(|n| (*epoch + 1).checked_sub(n)) {
                writes.push(Write::ForgetBefore(EpochNumber::new(oldest)));
            }
        }
        if let Some(validators) = &update.validators {
            let value = Part::Validators.encode(validators)?;
            writes.push(Write::Put(Part::Validators, epoch, value));
        }
        if let Some(drb_result) = &update.drb_result {
            let value = Part::DrbResult.encode(drb_result)?;
            writes.push(Write::Put(Part::DrbResult, epoch, value));
        }
        if let Some(root) = &update.root {
            writes.push(Write::Put(Part::Root, epoch, Part::Root.encode(root)?));
        }
        self.backend.write(writes).await
    }

    /// The first `limit` events from `from` on, up to L1 block `to` included, that the store
    /// holds, in L1 order. The next page starts after the last event returned.
    ///
    /// A store with a [`Checkpoint`] holds no events up to its block.
    pub async fn events(
        &self,
        from: EventKey,
        to: u64,
        limit: usize,
    ) -> anyhow::Result<StakeEvents> {
        let (until, stored) = self.backend.events(from, to, limit).await?;
        let Some(until) = until else {
            return Ok(StakeEvents::default());
        };
        let mut events = Vec::new();
        for (key, value) in stored {
            let event = unformatted(&value)
                .and_then(|json| Ok(serde_json::from_slice(json)?))
                .with_context(|| format!("stake-table event at {}/{}", key.0, key.1))?;
            events.push((key, event));
        }
        Ok(StakeEvents {
            until: Some(until),
            events,
        })
    }

    /// Stores `events`, and that every event up to `l1_finalized` is stored, unless the store
    /// holds events up to a later block already.
    pub async fn save_events(
        &self,
        l1_finalized: u64,
        events: Vec<(EventKey, StakeTableEvent)>,
    ) -> anyhow::Result<()> {
        let events = events
            .into_iter()
            .map(|(key, event)| {
                let mut bytes = vec![FORMAT];
                serde_json::to_writer(&mut bytes, &event)?;
                Ok((key, bytes.into()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        self.backend
            .write(vec![Write::Events {
                events,
                until: l1_finalized,
            }])
            .await
    }

    /// The checkpoint the store holds, if any.
    pub async fn checkpoint(&self) -> anyhow::Result<Option<Checkpoint>> {
        let Some((epoch, value)) = self.backend.checkpoint().await? else {
            return Ok(None);
        };
        let checkpoint: Checkpoint = unformatted(&value)
            .and_then(|json| Ok(serde_json::from_slice(json)?))
            .context("decoding the checkpoint")?;
        ensure!(
            checkpoint.epoch == epoch,
            "the checkpoint of epoch {} is stored as of epoch {epoch}",
            checkpoint.epoch
        );
        Ok(Some(checkpoint))
    }

    /// Replaces the checkpoint of epoch `expected`, or none, with `checkpoint`, and deletes the
    /// events up to its block, in one commit.
    ///
    /// Fails with [`CheckpointMoved`] and changes nothing if the store holds another checkpoint
    /// than `expected`, as when another writer moved it first.
    pub async fn save_checkpoint(
        &self,
        expected: Option<EpochNumber>,
        checkpoint: &Checkpoint,
    ) -> anyhow::Result<()> {
        let mut value = vec![FORMAT];
        serde_json::to_writer(&mut value, checkpoint)?;
        self.backend
            .write(vec![Write::Checkpoint {
                expected,
                epoch: checkpoint.epoch,
                l1_block: checkpoint.l1_block,
                value: value.into(),
            }])
            .await
    }

    /// Forgets every part of the epochs before `epoch`.
    pub async fn forget_before(&self, epoch: EpochNumber) -> anyhow::Result<()> {
        self.backend.write(vec![Write::ForgetBefore(epoch)]).await
    }

    /// The progress of the DRB computation of `epoch`.
    pub async fn drb_input(&self, epoch: u64) -> anyhow::Result<Option<DrbInput>> {
        self.get_part(Part::DrbInput, EpochNumber::new(epoch)).await
    }

    /// Stores the progress of a DRB computation; an error if older than the progress stored.
    pub async fn save_drb_input(&self, input: DrbInput) -> anyhow::Result<()> {
        self.backend.write(vec![Write::DrbInput(input)]).await
    }

    /// Forgets the events, the checkpoint and every epoch's stake table, validators, DRB result and
    /// root, so that the stake tables are derived again from L1. DRB progress is kept: it does not
    /// follow from L1.
    pub(crate) async fn clear_stake_tables(&self) -> anyhow::Result<()> {
        let mut writes = vec![Write::ClearEvents];
        writes
            .extend([Part::Stake, Part::Validators, Part::DrbResult, Part::Root].map(Write::Clear));
        self.backend.write(writes).await
    }

    /// The latest `limit` epochs before `before` that the store keeps a stake table of, latest
    /// first; without `before`, the latest `limit`.
    pub(crate) async fn stake_epochs(
        &self,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<EpochNumber>> {
        self.backend.epochs(Part::Stake, before, limit).await
    }

    pub(crate) async fn get_part<V>(
        &self,
        part: Part,
        epoch: EpochNumber,
    ) -> anyhow::Result<Option<V>>
    where
        V: DeserializeOwned,
    {
        self.backend
            .get(part, epoch)
            .await?
            .map(|value| part.decode(epoch, &value))
            .transpose()
    }
}

/// Where membership is kept.
#[async_trait]
pub(crate) trait Backend: Send + Sync + 'static {
    /// The value of `part` of `epoch`.
    async fn get(&self, part: Part, epoch: EpochNumber) -> anyhow::Result<Option<Bytes>>;

    /// The latest `limit` epochs before `before` that `part` has a value for, latest first;
    /// without `before`, the latest `limit`.
    async fn epochs(
        &self,
        part: Part,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<EpochNumber>>;

    /// The values of `part` of its latest `limit` epochs before `before`, latest first; without
    /// `before`, of its latest `limit`.
    async fn values(
        &self,
        part: Part,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, Bytes)>>;

    /// The L1 block up to which every event is stored, and the first `limit` events from `from`
    /// on, up to the earlier of L1 block `to` and that block, in L1 order: both as of one moment.
    async fn events(
        &self,
        from: EventKey,
        to: u64,
        limit: usize,
    ) -> anyhow::Result<(Option<u64>, Vec<(EventKey, Bytes)>)>;

    /// The epoch of the stored checkpoint and its value.
    async fn checkpoint(&self) -> anyhow::Result<Option<(EpochNumber, Bytes)>>;

    /// Applies `writes` in order, in one commit. The writes that depend on what is stored read it
    /// in the same commit, and no other write of this or another process comes in between.
    async fn write(&self, writes: Vec<Write>) -> anyhow::Result<()>;
}

/// A part of what is kept per epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Stake,
    Validators,
    DrbResult,
    DrbInput,
    Root,
}

impl Part {
    pub(crate) const ALL: [Self; 5] = [
        Self::Stake,
        Self::Validators,
        Self::DrbResult,
        Self::DrbInput,
        Self::Root,
    ];

    /// The part's name, from which kv names its table.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Stake => "stake",
            Self::Validators => "validators",
            Self::DrbResult => "drb_results",
            Self::DrbInput => "drb_inputs",
            Self::Root => "epoch_roots",
        }
    }

    /// `value` as stored: [`FORMAT`], then its encoding.
    ///
    /// The validators are JSON, as espresso-node keeps them, like the events; the rest bincode.
    pub(crate) fn encode<V: Serialize>(self, value: &V) -> anyhow::Result<Bytes> {
        let mut bytes = vec![FORMAT];
        match self {
            Self::Validators => serde_json::to_writer(&mut bytes, value)?,
            _ => bincode::serialize_into(&mut bytes, value)?,
        }
        Ok(bytes.into())
    }

    pub(crate) fn decode<V: serde::de::DeserializeOwned>(
        self,
        epoch: EpochNumber,
        bytes: &[u8],
    ) -> anyhow::Result<V> {
        let value = unformatted(bytes).and_then(|bytes| match self {
            Self::Validators => serde_json::from_slice(bytes).map_err(anyhow::Error::from),
            _ => bincode::deserialize(bytes).map_err(anyhow::Error::from),
        });
        value.with_context(|| format!("decoding {} of epoch {epoch}", self.name()))
    }
}

/// A write to a [`Backend`].
#[derive(Clone, Debug)]
pub(crate) enum Write {
    Put(Part, EpochNumber, Bytes),

    /// Stores the stake table of the epoch; see [`Write::stake_value`].
    Stake(EpochNumber, StakeTuple),

    /// Stores DRB progress; see [`Write::drb_input_value`].
    DrbInput(DrbInput),

    /// Deletes every part of the epochs before the given one.
    ForgetBefore(EpochNumber),

    /// Deletes every epoch's value of the part.
    Clear(Part),

    /// Stores the events and that every event up to `until` is stored, unless the store holds
    /// events up to a later block already.
    Events {
        events: Vec<(EventKey, Bytes)>,
        until: u64,
    },

    /// Stores the checkpoint `value` of `epoch` and deletes the events up to `l1_block`, if the
    /// stored checkpoint is of epoch `expected`, or none is stored and `expected` is none; fails
    /// with [`CheckpointMoved`] otherwise.
    Checkpoint {
        expected: Option<EpochNumber>,
        epoch: EpochNumber,
        l1_block: u64,
        value: Bytes,
    },

    /// Deletes the events, the record of how far they go, and the checkpoint.
    ClearEvents,
}

impl Write {
    /// The stake table to store over `stored`: `stake`, with the stored block reward and hash
    /// where `stake` has none, and always the scheme of `stake`. A stored table that does not
    /// decode, as after a change of its encoding, is replaced as if there were none.
    pub(crate) fn stake_value(
        epoch: EpochNumber,
        stored: Option<&[u8]>,
        (validators, reward, hash, scheme): StakeTuple,
    ) -> anyhow::Result<Bytes> {
        let stored: Option<StakeTuple> = stored.and_then(|bytes| {
            Part::Stake
                .decode(epoch, bytes)
                .inspect_err(
                    |err| tracing::warn!(%epoch, "replacing a stored stake table: {err:#}"),
                )
                .ok()
        });
        let (stored_reward, stored_hash) = stored.map_or((None, None), |(_, r, h, _)| (r, h));
        Part::Stake.encode(&(
            validators,
            reward.or(stored_reward),
            hash.or(stored_hash),
            scheme,
        ))
    }

    /// Checks that the checkpoint of epoch `stored` is the one a [`Write::Checkpoint`] `expected`.
    pub(crate) fn check_checkpoint(
        expected: Option<EpochNumber>,
        stored: Option<EpochNumber>,
    ) -> Result<(), CheckpointMoved> {
        match expected == stored {
            true => Ok(()),
            false => Err(CheckpointMoved { expected }),
        }
    }

    /// The DRB progress to store over `stored`: an error if older progress of the same
    /// computation.
    pub(crate) fn drb_input_value(
        stored: Option<&[u8]>,
        input: &DrbInput,
    ) -> anyhow::Result<Bytes> {
        let epoch = EpochNumber::new(input.epoch);
        if let Some(bytes) = stored {
            let stored: DrbInput = Part::DrbInput.decode(epoch, bytes)?;
            if stored.difficulty_level != input.difficulty_level {
                tracing::error!("Overwriting {stored:?} in storage with {input:?}");
            } else if stored.iteration >= input.iteration {
                bail!("DrbInput in storage {stored:?} is more recent than {input:?}");
            }
        }
        Part::DrbInput.encode(input)
    }
}

/// The encoding in `bytes`, a stored value, after its [`FORMAT`].
fn unformatted(bytes: &[u8]) -> anyhow::Result<&[u8]> {
    match bytes.split_first() {
        Some((&FORMAT, rest)) => Ok(rest),
        Some((format, _)) => bail!("a value of format {format}, this store reads {FORMAT}"),
        None => bail!("an empty value"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use committable::Committable;
    use espresso_types::{
        StakeTableHash,
        traits::{EventsPersistenceRead, MembershipPersistence},
    };
    use hotshot_types::traits::{signature_key::SchemeId, storage::Storage};

    use super::*;

    /// Runs every check on `fresh()`, a new empty store each time. Both backends must pass them.
    pub(crate) async fn conformance<F, Fut>(mut fresh: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = MembershipStore>,
    {
        keeps_what_it_retains(fresh().await).await;
        memberships_come_latest_first(fresh().await).await;
        stake_tables_come_in_pages(fresh().await).await;
        loading_events_reads_every_page(fresh().await).await;
        event_watermark(fresh().await).await;
        events_come_in_l1_order_within_the_range(fresh().await).await;
        clearing_forgets_all_but_drb_progress(fresh().await).await;
        a_stake_table_without_reward_keeps_the_stored_one(fresh().await).await;
        a_stake_table_keeps_its_scheme(fresh().await).await;
        start_epoch_info_holds_the_latest_drb_results(fresh().await).await;
        start_epoch_info_pairs_drb_results_with_roots(fresh().await).await;
        drb_progress_only_advances(fresh().await).await;
        an_unreadable_stake_table_is_replaced(fresh().await).await;
        numbers_past_the_stored_range_find_nothing(fresh().await).await;
        the_drb_result_is_the_stored_one(fresh().await).await;
        events_with_the_same_key_keep_the_last(fresh().await).await;
        a_checkpoint_replaces_the_events_up_to_its_block(fresh().await).await;
        a_moved_checkpoint_is_not_replaced(fresh().await).await;
    }

    /// Storing a stake table forgets the per-epoch data of epochs that fall out of what the store
    /// retains, if it does not retain all, and the latest stake tables come newest first.
    async fn keeps_what_it_retains(store: MembershipStore) {
        let newest = RETAINED_EPOCHS + 2;
        for epoch in 1..=newest {
            let epoch = EpochNumber::new(epoch);
            Storage::store_drb_result(&store, epoch, [epoch.u64() as u8; 32])
                .await
                .unwrap();
            store
                .store_stake(epoch, Default::default(), None, None, SchemeId::Bls)
                .await
                .unwrap();
        }
        let oldest = match store.retained {
            Some(retained) => newest + 1 - retained,
            None => 1,
        };
        for epoch in 1..oldest {
            let epoch = EpochNumber::new(epoch);
            assert!(store.load_stake(epoch).await.unwrap().is_none(), "{epoch}");
            assert!(
                MembershipPersistence::load_drb_result(&store, epoch)
                    .await
                    .unwrap()
                    .is_none(),
                "{epoch}"
            );
        }
        assert!(
            MembershipPersistence::load_drb_result(&store, EpochNumber::new(oldest))
                .await
                .unwrap()
                .is_some()
        );
        let latest = store.load_latest_stake(3).await.unwrap().unwrap();
        let epochs: Vec<_> = latest.iter().map(|(epoch, ..)| epoch.u64()).collect();
        assert_eq!(epochs, vec![newest, newest - 1, newest - 2]);
    }

    /// Every epoch with any part stored is listed, latest first, with what is stored of it, in
    /// pages that each start before the last epoch of the previous one.
    async fn memberships_come_latest_first(store: MembershipStore) {
        Storage::store_drb_result(&store, EpochNumber::new(2), [2; 32])
            .await
            .unwrap();
        store
            .store_stake(
                EpochNumber::new(5),
                Default::default(),
                None,
                None,
                SchemeId::Bls,
            )
            .await
            .unwrap();
        store
            .store_all_validators(EpochNumber::new(3), Default::default())
            .await
            .unwrap();
        let epochs = store.memberships(None, 10).await.unwrap();
        let listed: Vec<_> = epochs.iter().map(|(epoch, _)| epoch.u64()).collect();
        assert_eq!(listed, vec![5, 3, 2]);
        assert!(epochs[0].1.stake.is_some() && epochs[0].1.drb_result.is_none());
        assert_eq!(epochs[1].1.validators, Some(Default::default()));
        assert_eq!(epochs[2].1.drb_result, Some([2; 32]));

        let mut pages = Vec::new();
        let mut before = None;
        loop {
            let page = store.memberships(before, 2).await.unwrap();
            let Some((last, _)) = page.last() else {
                break;
            };
            before = Some(*last);
            pages.push(
                page.iter()
                    .map(|(epoch, _)| epoch.u64())
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(pages, vec![vec![5, 3], vec![2]]);
    }

    /// The event watermark only moves forward, and a read past it says how far it got.
    async fn event_watermark(store: MembershipStore) {
        assert_eq!(store.load_events(0, 10).await.unwrap().0, None);

        store.store_events(10, Vec::new()).await.unwrap();
        store.store_events(5, Vec::new()).await.unwrap();
        assert_eq!(
            store.load_events(0, 20).await.unwrap().0,
            Some(EventsPersistenceRead::UntilL1Block(10))
        );
        assert_eq!(
            store.load_events(0, 8).await.unwrap().0,
            Some(EventsPersistenceRead::Complete)
        );
    }

    /// A read returns the events of its blocks, both ends included, in L1 order, and none past
    /// the watermark.
    async fn events_come_in_l1_order_within_the_range(store: MembershipStore) {
        let event = |block: u64| {
            StakeTableEvent::Deregister(
                hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit {
                    validator: alloy::primitives::Address::with_last_byte(block as u8),
                },
            )
        };
        let events: Vec<_> = [(7, 1), (3, 2), (3, 0), (5, 0), (9, 0)]
            .into_iter()
            .map(|(block, index)| ((block, index), event(block)))
            .collect();
        store.save_events(8, events).await.unwrap();
        let read = store.events((3, 0), 7, 10).await.unwrap();
        assert_eq!(read.until, Some(8));
        let keys: Vec<_> = read.events.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, vec![(3, 0), (3, 2), (5, 0), (7, 1)]);
        assert_eq!(read.events[3].1, event(7));
        assert!(
            store
                .events((9, 0), 12, 10)
                .await
                .unwrap()
                .events
                .is_empty()
        );

        let mut pages = Vec::new();
        let mut from = (3, 0);
        loop {
            let page = store.events(from, 7, 2).await.unwrap();
            let Some(&(block, index)) = page.events.last().map(|(key, _)| key) else {
                break;
            };
            from = (block, index + 1);
            pages.push(page.events.iter().map(|(key, _)| *key).collect::<Vec<_>>());
        }
        assert_eq!(pages, vec![vec![(3, 0), (3, 2)], vec![(5, 0), (7, 1)]]);
    }

    /// Reading every event of a range takes as many pages as it needs.
    async fn loading_events_reads_every_page(store: MembershipStore) {
        let page = crate::persistence::PAGE as u64;
        let events: Vec<_> = (0..=page)
            .map(|index| {
                let validator = alloy::primitives::Address::with_last_byte(index as u8);
                let exit =
                    hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit { validator };
                ((index / 2, index % 2), StakeTableEvent::Deregister(exit))
            })
            .collect();
        store.save_events(page, events.clone()).await.unwrap();
        let (read, loaded) = store.load_events(0, page).await.unwrap();
        assert_eq!(read, Some(EventsPersistenceRead::Complete));
        assert_eq!(loaded, events);
    }

    /// Stake tables and their epochs come latest first, in pages that each start before the last
    /// epoch of the previous one.
    async fn stake_tables_come_in_pages(store: MembershipStore) {
        for epoch in 1..=5 {
            store
                .store_stake(
                    EpochNumber::new(epoch),
                    Default::default(),
                    None,
                    None,
                    SchemeId::Bls,
                )
                .await
                .unwrap();
        }
        let epochs = |list: Vec<EpochNumber>| list.into_iter().map(|e| e.u64()).collect::<Vec<_>>();
        assert_eq!(epochs(store.stake_epochs(None, 2).await.unwrap()), [5, 4]);
        let before = Some(EpochNumber::new(4));
        assert_eq!(epochs(store.stake_epochs(before, 2).await.unwrap()), [3, 2]);
        let stakes = store.stakes(before, 2).await.unwrap();
        assert_eq!(epochs(stakes.into_iter().map(|(e, _)| e).collect()), [3, 2]);
        let before = Some(EpochNumber::new(2));
        assert_eq!(epochs(store.stake_epochs(before, 2).await.unwrap()), [1]);
        let stored = store.stored_stake_epochs().await.unwrap();
        assert_eq!(stored, (1..=5).map(EpochNumber::new).collect());
    }

    /// Clearing forgets the events and everything derived from them, and keeps DRB progress.
    async fn clearing_forgets_all_but_drb_progress(store: MembershipStore) {
        let epoch = EpochNumber::new(4);
        store
            .store_stake(epoch, Default::default(), None, None, SchemeId::Bls)
            .await
            .unwrap();
        Storage::store_drb_result(&store, epoch, [4; 32])
            .await
            .unwrap();
        let input = DrbInput {
            epoch: 4,
            iteration: 1,
            value: [0; 32],
            difficulty_level: 10,
        };
        store.store_drb_input(input.clone()).await.unwrap();
        store.store_events(10, Vec::new()).await.unwrap();

        store.delete_stake_tables().await.unwrap();
        assert_eq!(
            store.membership(epoch).await.unwrap(),
            EpochMembership::default()
        );
        assert_eq!(
            store.events((0, 0), 10, 10).await.unwrap(),
            StakeEvents::default()
        );
        assert_eq!(store.drb_input(4).await.unwrap(), Some(input));
    }

    /// A stake table stored without a block reward or hash keeps the ones stored before.
    async fn a_stake_table_without_reward_keeps_the_stored_one(store: MembershipStore) {
        let epoch = EpochNumber::new(4);
        let reward = espresso_types::v0_3::RewardAmount::from(7u64);
        let hash = StakeTableHash::from_raw([9; 32]);
        store
            .store_stake(
                epoch,
                Default::default(),
                Some(reward),
                Some(hash),
                SchemeId::Bls,
            )
            .await
            .unwrap();
        store
            .store_stake(epoch, Default::default(), None, None, SchemeId::Bls)
            .await
            .unwrap();
        let (_, kept_reward, kept_hash, _) = store.load_stake(epoch).await.unwrap().unwrap();
        assert_eq!(kept_reward, Some(reward));
        assert_eq!(kept_hash, Some(hash));

        let newer = espresso_types::v0_3::RewardAmount::from(8u64);
        store
            .store_stake(epoch, Default::default(), Some(newer), None, SchemeId::Bls)
            .await
            .unwrap();
        let (_, kept_reward, kept_hash, _) = store.load_stake(epoch).await.unwrap().unwrap();
        assert_eq!(kept_reward, Some(newer));
        assert_eq!(kept_hash, Some(hash));
    }

    /// A stake table is stored with its scheme, and one stored over it brings its own.
    async fn a_stake_table_keeps_its_scheme(store: MembershipStore) {
        let epoch = EpochNumber::new(4);
        store
            .store_stake(epoch, Default::default(), None, None, SchemeId::SlhDsa)
            .await
            .unwrap();
        let (.., scheme) = store.load_stake(epoch).await.unwrap().unwrap();
        assert_eq!(scheme, SchemeId::SlhDsa);
        store
            .store_stake(epoch, Default::default(), None, None, SchemeId::Bls)
            .await
            .unwrap();
        let (.., scheme) = store.load_stake(epoch).await.unwrap().unwrap();
        assert_eq!(scheme, SchemeId::Bls);
        let latest = store.load_latest_stake(1).await.unwrap().unwrap();
        assert_eq!(latest[0].3, SchemeId::Bls);
    }

    /// A restarted node begins with no more than the latest retained DRB results.
    async fn start_epoch_info_holds_the_latest_drb_results(store: MembershipStore) {
        let newest = RETAINED_EPOCHS + 3;
        for epoch in 1..=newest {
            Storage::store_drb_result(&store, EpochNumber::new(epoch), [epoch as u8; 32])
                .await
                .unwrap();
        }
        let info = store.start_epoch_info().await.unwrap();
        let epochs: Vec<_> = info.iter().map(|i| i.epoch.u64()).collect();
        assert_eq!(
            epochs,
            (newest + 1 - RETAINED_EPOCHS..=newest).collect::<Vec<_>>()
        );
    }

    /// A restarted node begins with the DRB results stored, and the roots stored with them.
    async fn start_epoch_info_pairs_drb_results_with_roots(store: MembershipStore) {
        assert!(store.start_epoch_info().await.unwrap().is_empty());
        for epoch in [3, 4] {
            Storage::store_drb_result(&store, EpochNumber::new(epoch), [epoch as u8; 32])
                .await
                .unwrap();
        }
        let info = store.start_epoch_info().await.unwrap();
        let epochs: Vec<_> = info.iter().map(|i| (*i.epoch, i.drb_result[0])).collect();
        assert_eq!(epochs, vec![(3, 3), (4, 4)]);
        assert!(info.iter().all(|i| i.block_header.is_none()));
    }

    /// DRB progress is not replaced by older progress of the same computation.
    async fn drb_progress_only_advances(store: MembershipStore) {
        let input = |iteration| DrbInput {
            epoch: 3,
            iteration,
            value: [0; 32],
            difficulty_level: 10,
        };
        store.store_drb_input(input(5)).await.unwrap();
        store.store_drb_input(input(4)).await.unwrap_err();
        assert_eq!(store.load_drb_input(3).await.unwrap().iteration, 5);
        store.load_drb_input(4).await.unwrap_err();
    }

    /// A stored stake table that does not decode, as after a change of its encoding, does not
    /// block storing the epoch's table again.
    async fn an_unreadable_stake_table_is_replaced(store: MembershipStore) {
        let epoch = EpochNumber::new(4);
        let junk = Write::Put(Part::Stake, epoch, Bytes::from_static(b"junk"));
        store.backend.write(vec![junk]).await.unwrap();
        store.load_stake(epoch).await.unwrap_err();
        let reward = espresso_types::v0_3::RewardAmount::from(7u64);
        store
            .store_stake(epoch, Default::default(), Some(reward), None, SchemeId::Bls)
            .await
            .unwrap();
        let (_, stored, ..) = store.load_stake(epoch).await.unwrap().unwrap();
        assert_eq!(stored, Some(reward));
    }

    /// Epochs, L1 blocks and log indices past what a backend can store find nothing, rather than
    /// fail.
    async fn numbers_past_the_stored_range_find_nothing(store: MembershipStore) {
        let epoch = EpochNumber::new(4);
        store
            .store_stake(epoch, Default::default(), None, None, SchemeId::Bls)
            .await
            .unwrap();
        store.store_events(10, Vec::new()).await.unwrap();
        let far = EpochNumber::new(u64::MAX);
        assert_eq!(
            store.membership(far).await.unwrap(),
            EpochMembership::default()
        );
        let listed = store.memberships(Some(far), 10).await.unwrap();
        assert_eq!(listed.iter().map(|(e, _)| *e).collect::<Vec<_>>(), [epoch]);
        let read = store.events((u64::MAX, 0), u64::MAX, 10).await.unwrap();
        assert!(read.events.is_empty());
        let read = store.events((0, u64::MAX), u64::MAX, 10).await.unwrap();
        assert_eq!(read.until, Some(10));
    }

    /// Both traits read the stored DRB result, whether or not progress towards it is stored.
    async fn the_drb_result_is_the_stored_one(store: MembershipStore) {
        let epoch = EpochNumber::new(4);
        Storage::load_drb_result(&store, epoch).await.unwrap_err();
        Storage::store_drb_result(&store, epoch, [4; 32])
            .await
            .unwrap();
        assert_eq!(
            Storage::load_drb_result(&store, epoch).await.unwrap(),
            [4; 32]
        );
        assert_eq!(
            MembershipPersistence::load_drb_result(&store, epoch)
                .await
                .unwrap(),
            Some([4; 32])
        );
    }

    /// Of several events with the same key in one write, the last is kept.
    async fn events_with_the_same_key_keep_the_last(store: MembershipStore) {
        let event = |byte: u8| {
            StakeTableEvent::Deregister(
                hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit {
                    validator: alloy::primitives::Address::with_last_byte(byte),
                },
            )
        };
        let events = vec![((3, 0), event(1)), ((3, 0), event(2))];
        store.save_events(5, events).await.unwrap();
        let read = store.events((0, 0), 5, 10).await.unwrap();
        assert_eq!(read.events, vec![((3, 0), event(2))]);
    }

    /// A stored checkpoint reads back with the same commitment, the events up to its block are
    /// deleted and later ones kept, and clearing the stake tables forgets it.
    async fn a_checkpoint_replaces_the_events_up_to_its_block(store: MembershipStore) {
        let events: Vec<_> = (1..=4)
            .map(|block| deregister(block, block as u8))
            .collect();
        store.save_events(4, events.clone()).await.unwrap();
        let checkpoint = checkpoint(7, 2);
        store.save_checkpoint(None, &checkpoint).await.unwrap();

        let stored = store.checkpoint().await.unwrap().unwrap();
        assert_eq!(stored.state.commit(), checkpoint.state.commit());
        assert_eq!(stored, checkpoint);
        let read = store.events((0, 0), u64::MAX, 10).await.unwrap();
        assert_eq!((read.until, read.events), (Some(4), events[2..].to_vec()));

        store.clear_stake_tables().await.unwrap();
        assert_eq!(store.checkpoint().await.unwrap(), None);
    }

    /// A checkpoint replaces only the one its writer expected, so that of writers that both move
    /// it, the later one changes nothing.
    async fn a_moved_checkpoint_is_not_replaced(store: MembershipStore) {
        let events: Vec<_> = (1..=4)
            .map(|block| deregister(block, block as u8))
            .collect();
        store.save_events(4, events.clone()).await.unwrap();
        let first = checkpoint(7, 1);
        store.save_checkpoint(None, &first).await.unwrap();

        let err = store
            .save_checkpoint(None, &checkpoint(8, 3))
            .await
            .unwrap_err();
        assert!(err.is::<CheckpointMoved>(), "{err:#}");
        let err = store
            .save_checkpoint(Some(EpochNumber::new(6)), &checkpoint(8, 3))
            .await
            .unwrap_err();
        assert!(err.is::<CheckpointMoved>(), "{err:#}");
        assert_eq!(store.checkpoint().await.unwrap(), Some(first));
        let read = store.events((0, 0), u64::MAX, 10).await.unwrap();
        assert_eq!(read.events, events[1..].to_vec());

        let second = checkpoint(8, 3);
        store
            .save_checkpoint(Some(EpochNumber::new(7)), &second)
            .await
            .unwrap();
        assert_eq!(store.checkpoint().await.unwrap(), Some(second));
    }

    /// An event at L1 block `block` that deregisters the validator ending in `byte`.
    fn deregister(block: u64, byte: u8) -> (EventKey, StakeTableEvent) {
        let validator = alloy::primitives::Address::with_last_byte(byte);
        let exit = hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit { validator };
        ((block, 0), StakeTableEvent::Deregister(exit))
    }

    /// A checkpoint of `epoch` at L1 block `l1_block`, of a state with validators, an exit and
    /// used keys.
    fn checkpoint(epoch: u64, l1_block: u64) -> Checkpoint {
        use espresso_types::v0_3::RegisteredValidator;

        let validators: RegisteredValidatorMap = (0..2)
            .map(|_| {
                let validator = RegisteredValidator::mock();
                (validator.account, validator)
            })
            .collect();
        let bls = validators
            .values()
            .filter_map(|v| v.stake_table_key)
            .collect();
        let schnorr = validators
            .values()
            .filter_map(|v| v.state_ver_key.clone())
            .collect();
        let exits = [alloy::primitives::Address::with_last_byte(9)].into();
        let state = StakeTableState::new(validators, exits, bls, schnorr, Default::default());
        Checkpoint::new(EpochNumber::new(epoch), l1_block, state)
    }

    /// The bytes the store keeps of each part and of an event.
    ///
    /// Existing stores hold them, so they must not change, also when the types they come from
    /// change. `data/{name}.bin` holds each. On a mismatch the test writes the bytes it got to
    /// `data/{name}-actual.bin`.
    #[tokio::test]
    async fn stored_encodings_do_not_change() {
        use std::collections::HashMap;

        use alloy::primitives::{Address, U256};
        use consensus_store::mem::MemStore;
        use espresso_types::{
            Leaf2, NodeState, ValidatedState,
            v0_3::{RegisteredValidator, RewardAmount},
        };
        use hotshot_types::{
            signature_key::{BLSPubKey, SchnorrPubKey},
            traits::signature_key::{SignatureKey, StateSignatureKey},
        };
        use versions::NEW_PROTOCOL_VERSION;

        let account = Address::with_last_byte(1);
        let validator = RegisteredValidator {
            account,
            stake_table_key: Some(BLSPubKey::generated_from_seed_indexed([1; 32], 0).0),
            state_ver_key: Some(SchnorrPubKey::generated_from_seed_indexed([1; 32], 0).0),
            stake: U256::from(10),
            commission: 5,
            delegators: HashMap::from([(Address::with_last_byte(2), U256::from(10))]),
            authenticated: true,
            x25519_key: None,
            p2p_addr: None,
            slh_dsa_key: None,
        };
        let validators: RegisteredValidatorMap = [(account, validator.clone())].into();
        let stake: StakeTuple = (
            [(account, validator.try_into().unwrap())].into(),
            Some(RewardAmount::from(7u64)),
            Some(StakeTableHash::from_raw([3; 32])),
            SchemeId::Bls,
        );
        let drb_input = DrbInput {
            epoch: 4,
            iteration: 5,
            value: [6; 32],
            difficulty_level: 7,
        };
        let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
        let state = ValidatedState {
            chain_config: instance.chain_config.into(),
            ..Default::default()
        };
        let leaf = Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await;
        let root = leaf.block_header().clone();
        let store = MembershipStore::kv(Arc::new(MemStore::new()));
        let event = StakeTableEvent::Deregister(
            hotshot_contract_adapter::sol_types::StakeTableV3::ValidatorExit { validator: account },
        );
        store
            .save_events(1, vec![((1, 0), event.clone())])
            .await
            .unwrap();
        let (_, mut events) = store.backend.events((0, 0), 1, 1).await.unwrap();
        let encoded = [
            ("stake", Part::Stake.encode(&stake).unwrap()),
            ("validators", Part::Validators.encode(&validators).unwrap()),
            ("drb_result", Part::DrbResult.encode(&[8u8; 32]).unwrap()),
            ("drb_input", Part::DrbInput.encode(&drb_input).unwrap()),
            ("epoch_root", Part::Root.encode(&root).unwrap()),
            ("event", events.pop().unwrap().1),
        ];

        let data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let mut changed = Vec::new();
        for (name, actual) in &encoded {
            let expected = std::fs::read(data.join(format!("{name}.bin"))).unwrap_or_default();
            if actual[..] != expected[..] {
                std::fs::write(data.join(format!("{name}-actual.bin")), actual).unwrap();
                changed.push(*name);
            }
        }
        assert!(
            changed.is_empty(),
            "changed: {changed:?}; see data/*-actual.bin"
        );

        let epoch = EpochNumber::new(4);
        let [stake_bytes, validators_bytes, _, input_bytes, root_bytes, _] =
            encoded.map(|(_, bytes)| bytes);
        assert_eq!(
            Part::Stake
                .decode::<StakeTuple>(epoch, &stake_bytes)
                .unwrap(),
            stake
        );
        let decoded: RegisteredValidatorMap =
            Part::Validators.decode(epoch, &validators_bytes).unwrap();
        assert_eq!(decoded, validators);
        assert_eq!(
            Part::DrbInput
                .decode::<DrbInput>(epoch, &input_bytes)
                .unwrap(),
            drb_input
        );
        assert_eq!(
            Part::Root.decode::<Header>(epoch, &root_bytes).unwrap(),
            root
        );
        let loaded = store.events((0, 0), 1, 1).await.unwrap();
        assert_eq!(loaded.events, [((1, 0), event)]);
    }
}
