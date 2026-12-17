//! The decide log as the service serves it, read from the consensus store.

use std::{ops::Range, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Committable;
use consensus_api::{
    BODY_FORMAT,
    proto::{
        BlocksFrontier, Body, Certificate2, Decided as Entry, RewardBalance, StakeTable, State,
        StateCert, VidCommon, blocks_frontier, body, certificate2, state, state_cert, vid_common,
    },
};
use consensus_store::Store;
use espresso_types::{
    v0_3::{EventKey, RewardAmount},
    v0_4::RewardAccountV2,
};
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
///
/// A state whose reward changes do not decode is left out, as a store does with a state it cannot
/// read, so that the entry is still sent.
pub(super) fn entry<T: NodeType>(decided: Decided<T>, epoch_height: u64) -> anyhow::Result<Entry> {
    let leaf = &decided.leaf;
    let state = decided.state.as_ref().and_then(|change| {
        let changes: Vec<(RewardAccountV2, RewardAmount)> =
            match bincode::deserialize(&change.reward_changes) {
                Ok(changes) => changes,
                Err(err) => {
                    tracing::warn!(%err, height = leaf.height(), "leaving out a state that does not decode");
                    return None;
                },
            };
        let frontier = (!change.frontier.is_empty()).then(|| BlocksFrontier {
            frontier: Some(blocks_frontier::Frontier::BlocksFrontier(
                change.frontier.clone().into(),
            )),
        });
        Some(State {
            frontier,
            config: Some(state::Config::ChainConfig(change.chain_config.clone().into())),
            reward_changes: changes
                .into_iter()
                .map(|(account, amount)| RewardBalance {
                    account: Bytes::copy_from_slice(account.0.as_slice()),
                    amount: Bytes::copy_from_slice(&amount.0.to_be_bytes::<32>()),
                })
                .collect(),
        })
    });
    let body = Body {
        format: BODY_FORMAT,
        proposal: Some(body::Proposal::Leaf2(encode(leaf)?)),
        cert1: Some(body::Cert1::Certificate1(encode(&decided.cert1)?)),
        cert2: decided
            .cert2
            .as_ref()
            .map(|cert2| {
                anyhow::Ok(Certificate2 {
                    certificate: Some(certificate2::Certificate::Certificate2(encode(cert2)?)),
                })
            })
            .transpose()?,
        vid_common: decided
            .vid_common
            .as_ref()
            .map(|common| {
                anyhow::Ok(VidCommon {
                    common: Some(vid_common::Common::AvidmGf2Common(encode(common)?)),
                })
            })
            .transpose()?,
        state_cert: decided
            .state_cert
            .as_ref()
            .map(|cert| {
                let bytes = encode(cert)?;
                anyhow::Ok(StateCert {
                    certificate: Some(
                        state_cert::Certificate::LightClientStateUpdateCertificateV2(bytes),
                    ),
                })
            })
            .transpose()?,
        state,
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
