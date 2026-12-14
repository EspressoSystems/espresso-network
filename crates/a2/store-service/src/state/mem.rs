//! The state after the newest heights in memory.

use std::{collections::BTreeMap, sync::Mutex};

use async_trait::async_trait;
use bytes::Bytes;

use super::{Backend, RowWrite};

#[derive(Debug, Default)]
pub(super) struct Mem {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The rows by height, each with its `rewards_at`.
    rows: BTreeMap<u64, (u64, Bytes)>,
    rewards: BTreeMap<u64, Bytes>,
    chain_configs: BTreeMap<Bytes, Bytes>,
    fee_balances: Option<Bytes>,
}

#[async_trait]
impl Backend for Mem {
    async fn row(&self, height: u64) -> anyhow::Result<Option<Bytes>> {
        let state = self.state.lock().unwrap();
        Ok(state.rows.get(&height).map(|(_, row)| row.clone()))
    }

    async fn newest_row(&self) -> anyhow::Result<Option<(u64, Bytes)>> {
        let state = self.state.lock().unwrap();
        let newest = state.rows.last_key_value();
        Ok(newest.map(|(height, (_, row))| (*height, row.clone())))
    }

    async fn rewards(&self, at: u64) -> anyhow::Result<Option<Bytes>> {
        Ok(self.state.lock().unwrap().rewards.get(&at).cloned())
    }

    async fn chain_config(&self, commitment: &[u8]) -> anyhow::Result<Option<Bytes>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .chain_configs
            .get(commitment)
            .cloned())
    }

    async fn fee_balances(&self) -> anyhow::Result<Option<Bytes>> {
        Ok(self.state.lock().unwrap().fee_balances.clone())
    }

    async fn put_row(&self, write: RowWrite) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state
            .rows
            .entry(write.height)
            .or_insert((write.rewards_at, write.row));
        let (commitment, config) = write.config;
        state.chain_configs.entry(commitment).or_insert(config);
        if let Some(rewards) = write.rewards {
            state.rewards.entry(write.height).or_insert(rewards);
        }
        state.rows = state.rows.split_off(&write.keep_from);
        if let Some(oldest) = state.rows.values().map(|(at, _)| *at).min() {
            state.rewards = state.rewards.split_off(&oldest);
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
}
