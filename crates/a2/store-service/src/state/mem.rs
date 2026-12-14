//! The state after the heights followed, in memory.

use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Included},
    sync::Mutex,
};

use async_trait::async_trait;
use bytes::Bytes;

use super::{Backend, RewardRow, RowWrite};

#[derive(Debug, Default)]
pub(super) struct Mem {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    rows: BTreeMap<u64, Bytes>,
    reward_changes: BTreeMap<u64, Bytes>,
    reward_balances: BTreeMap<u64, Bytes>,
    chain_configs: BTreeMap<Bytes, Bytes>,
    fee_balances: Option<Bytes>,
}

#[async_trait]
impl Backend for Mem {
    async fn row(&self, height: u64) -> anyhow::Result<Option<Bytes>> {
        Ok(self.state.lock().unwrap().rows.get(&height).cloned())
    }

    async fn newest_row(&self) -> anyhow::Result<Option<(u64, Bytes)>> {
        let state = self.state.lock().unwrap();
        let newest = state.rows.last_key_value();
        Ok(newest.map(|(height, row)| (*height, row.clone())))
    }

    async fn rewards(&self, height: u64) -> anyhow::Result<Option<(Bytes, Vec<Bytes>)>> {
        let state = self.state.lock().unwrap();
        let Some((&at, all)) = state.reward_balances.range(..=height).next_back() else {
            return Ok(None);
        };
        let changes = state.reward_changes.range((Excluded(at), Included(height)));
        Ok(Some((
            all.clone(),
            changes.map(|(_, c)| c.clone()).collect(),
        )))
    }

    async fn chain_config(&self, commitment: &[u8]) -> anyhow::Result<Option<Bytes>> {
        let state = self.state.lock().unwrap();
        Ok(state.chain_configs.get(commitment).cloned())
    }

    async fn fee_balances(&self) -> anyhow::Result<Option<Bytes>> {
        Ok(self.state.lock().unwrap().fee_balances.clone())
    }

    async fn put_row(&self, write: RowWrite) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.rows.entry(write.height).or_insert(write.row);
        let (commitment, config) = write.config;
        state.chain_configs.entry(commitment).or_insert(config);
        match write.rewards {
            None => {},
            Some(RewardRow::Changes(changes)) => {
                state.reward_changes.entry(write.height).or_insert(changes);
            },
            Some(RewardRow::All(balances)) => {
                state
                    .reward_balances
                    .entry(write.height)
                    .or_insert(balances);
            },
        }
        Ok(())
    }

    async fn put_chain_config(&self, commitment: Bytes, config: Bytes) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.chain_configs.entry(commitment).or_insert(config);
        Ok(())
    }

    async fn put_fee_balances(&self, balances: Bytes) -> anyhow::Result<()> {
        self.state.lock().unwrap().fee_balances = Some(balances);
        Ok(())
    }

    async fn prune_below(&self, height: u64) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.rows = state.rows.split_off(&height);
        let Some(&at) = state
            .reward_balances
            .range(..=height)
            .next_back()
            .map(|(h, _)| h)
        else {
            return Ok(());
        };
        state.reward_balances = state.reward_balances.split_off(&at);
        state.reward_changes = state.reward_changes.split_off(&(at + 1));
        Ok(())
    }
}
