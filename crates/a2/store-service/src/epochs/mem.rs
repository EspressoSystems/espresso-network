//! Stake tables and service records in memory.

use std::{collections::BTreeMap, sync::Mutex};

use async_trait::async_trait;
use bytes::Bytes;

use super::{Backend, merge};

#[derive(Debug, Default)]
pub(super) struct Mem {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    stake_tables: BTreeMap<u64, Bytes>,
    service_records: BTreeMap<u64, Vec<Bytes>>,
}

#[async_trait]
impl Backend for Mem {
    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Option<Bytes>> {
        Ok(self.state.lock().unwrap().stake_tables.get(&epoch).cloned())
    }

    async fn service_records(
        &self,
        epoch: Option<u64>,
    ) -> anyhow::Result<Option<(u64, Vec<Bytes>)>> {
        let state = self.state.lock().unwrap();
        let found = match epoch {
            Some(epoch) => state.service_records.get_key_value(&epoch),
            None => state.service_records.last_key_value(),
        };
        Ok(found.map(|(epoch, records)| (*epoch, records.clone())))
    }

    async fn put_stake_table(&self, epoch: u64, table: Bytes) -> anyhow::Result<()> {
        self.state.lock().unwrap().stake_tables.insert(epoch, table);
        Ok(())
    }

    async fn delete_stake_tables_before(&self, epoch: u64) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.stake_tables = state.stake_tables.split_off(&epoch);
        Ok(())
    }

    async fn add_service_records(
        &self,
        epoch: u64,
        records: Vec<Bytes>,
        keep_from: u64,
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        let held = state.service_records.remove(&epoch).unwrap_or_default();
        let merged = merge(epoch, held, records);
        if !merged.is_empty() {
            state.service_records.insert(epoch, merged);
        }
        state.service_records = state.service_records.split_off(&keep_from);
        Ok(())
    }
}
