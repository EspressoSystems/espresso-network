//! The decide log as the service serves it, read from the consensus store.

use std::{ops::Range, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Committable;
use consensus_api::{
    BODY_FORMAT,
    proto::{Body, Decided as Entry, StakeTable, State},
};
use consensus_store::Store;
use espresso_types::v0_3::EventKey;
use hotshot_types::{data::EpochNumber, traits::node_implementation::NodeType};
use membership::StakeEvents;
use serde::Serialize;
use tokio::sync::watch;

use super::Source;
use crate::store::{ConsensusStore, Decided};

/// The stake tables the node has built, which the application encodes.
#[async_trait]
pub trait StakeTables: Send + Sync + 'static {
    /// The encoded stake table of `epoch` and what the node stores of the epoch's membership, if
    /// the node has built the table.
    async fn stake_table(&self, epoch: EpochNumber) -> anyhow::Result<Option<StakeTable>>;

    /// The first `limit` L1 stake-table events from `from` on that the node holds, and the L1
    /// block up to which it holds every event.
    async fn events(&self, from: EventKey, limit: usize) -> anyhow::Result<StakeEvents>;
}

/// The [`Source`] over a node's consensus store.
pub(super) struct StoreSource<T, S> {
    store: ConsensusStore<T, S>,
    epoch_height: u64,
    stake_tables: Arc<dyn StakeTables>,
}

impl<T: NodeType, S: Store> StoreSource<T, S> {
    /// A source over `store`, whose chain has epochs of `epoch_height` blocks, sending the stake
    /// tables of `stake_tables`.
    pub(super) fn new(
        store: ConsensusStore<T, S>,
        epoch_height: u64,
        stake_tables: Arc<dyn StakeTables>,
    ) -> Self {
        Self {
            store,
            epoch_height,
            stake_tables,
        }
    }

    /// Runs `f` on the store on a blocking thread.
    async fn blocking<R: Send + 'static>(
        &self,
        f: impl FnOnce(&ConsensusStore<T, S>) -> anyhow::Result<R> + Send + 'static,
    ) -> anyhow::Result<R> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(&store)).await?
    }
}

#[async_trait]
impl<T: NodeType, S: Store> Source for StoreSource<T, S> {
    async fn decided(&self, from: u64, limit: usize) -> anyhow::Result<Vec<Entry>> {
        let epoch_height = self.epoch_height;
        let entries = self.blocking(move |s| s.decided_from(from, limit)).await?;
        entries
            .into_iter()
            .map(|decided| entry(decided, epoch_height))
            .collect()
    }

    async fn earliest(&self) -> anyhow::Result<Option<u64>> {
        self.blocking(|s| s.earliest_decided()).await
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.store.decide_log_changes()
    }

    async fn ack(&self, ranges: Vec<Range<u64>>) -> anyhow::Result<()> {
        self.store.ack(&ranges).await
    }

    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Option<StakeTable>> {
        self.stake_tables.stake_table(EpochNumber::new(epoch)).await
    }

    async fn stake_events(&self, from: EventKey, limit: usize) -> anyhow::Result<StakeEvents> {
        self.stake_tables.events(from, limit).await
    }

    async fn service_records(&self, epoch: u64) -> anyhow::Result<Vec<Bytes>> {
        self.blocking(move |s| s.service_records(EpochNumber::new(epoch)))
            .await
    }
}

/// A decide log entry as the service sends it.
pub(super) fn entry<T: NodeType>(decided: Decided<T>, epoch_height: u64) -> anyhow::Result<Entry> {
    let leaf = &decided.leaf;
    let body = Body {
        format: BODY_FORMAT,
        proposal: encode(leaf)?,
        cert1: encode(&decided.cert1)?,
        cert2: encode_maybe(decided.cert2.as_ref())?,
        vid_common: encode_maybe(decided.vid_common.as_ref())?,
        state_cert: encode_maybe(decided.state_cert.as_ref())?,
        state: decided.state.as_ref().map(|state| State {
            frontier: state.frontier.clone().into(),
            chain_config: state.chain_config.clone().into(),
            reward_changes: state.reward_changes.clone().into(),
        }),
    };
    Ok(Entry {
        height: leaf.height(),
        view: *leaf.view_number(),
        epoch: leaf.epoch(epoch_height).map_or(0, |epoch| *epoch),
        block_hash: encode(&leaf.commit())?,
        parent_hash: encode(&leaf.parent_commitment())?,
        payload_commitment: encode(&leaf.payload_commitment())?,
        body: Some(body),
    })
}

fn encode<V: Serialize>(value: &V) -> anyhow::Result<Bytes> {
    Ok(bincode::serialize(value)?.into())
}

/// `value` encoded, or no bytes for no value.
fn encode_maybe<V: Serialize>(value: Option<&V>) -> anyhow::Result<Bytes> {
    Ok(value.map(encode).transpose()?.unwrap_or_default())
}
