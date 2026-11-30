//! A backend in memory, for tests and for a single process that keeps nothing across restarts.

use std::{
    collections::BTreeMap,
    ops::{Range, RangeBounds, RangeInclusive},
    sync::Mutex,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use tokio::sync::watch;

use crate::{AppWrite, Backend, Column, KeyBounds, Part, PayloadIndex, Row, TableName, Totals};

#[derive(Debug)]
pub struct MemBackend {
    state: Mutex<State>,
    changes: watch::Sender<u64>,

    /// Held while a payload's use is recorded or the payload expires, so that neither runs
    /// during the other.
    payload_uses: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct State {
    rows: BTreeMap<u64, Row>,
    parts: BTreeMap<(u64, Part), Bytes>,
    app: BTreeMap<(TableName, Bytes), Bytes>,
    floor: u64,

    /// When each payload was last in use, by VID commitment, in seconds since the epoch.
    payload_uses: BTreeMap<String, u64>,

    /// Lease name to its holder and when its time runs out.
    leases: BTreeMap<String, (String, Instant)>,
}

impl Default for MemBackend {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changes: watch::channel(0).0,
            payload_uses: tokio::sync::Mutex::new(()),
        }
    }
}

impl MemBackend {
    fn write(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        self.changes.send_modify(|n| *n += 1);
    }

    fn read<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.state.lock().unwrap())
    }

    /// The decoded [`Part::Index`] of each stored height in `heights`, in height order.
    fn indexes(&self, heights: impl RangeBounds<u64>) -> Vec<(u64, anyhow::Result<PayloadIndex>)> {
        self.read(|state| {
            state
                .parts
                .iter()
                .filter(|((height, part), _)| *part == Part::Index && heights.contains(height))
                .map(|((height, _), bytes)| (*height, crate::decode(bytes)))
                .collect()
        })
    }
}

/// Applies `writes` to the application tables of `state`.
fn apply(state: &mut State, writes: Vec<AppWrite>) {
    for write in writes {
        match write {
            AppWrite::Put { table, key, value } => {
                state.app.insert((table, key), value);
            },
            AppWrite::Delete { table, key } => {
                state.app.remove(&(table, key));
            },
            AppWrite::DeleteBefore { table, key } => {
                state.app.retain(|(t, k), _| *t != table || *k >= key);
            },
            AppWrite::Clear { table } => state.app.retain(|(t, _), _| *t != table),
        }
    }
}

#[async_trait]
impl Backend for MemBackend {
    async fn put_with(
        &self,
        row: Row,
        parts: Vec<(Part, Bytes)>,
        writes: Vec<AppWrite>,
    ) -> anyhow::Result<()> {
        self.write(|state| {
            if row.height < state.floor {
                return;
            }
            let height = row.height;
            state.rows.entry(height).or_insert(row);
            for (part, data) in parts {
                state.parts.entry((height, part)).or_insert(data);
            }
            apply(state, writes);
        });
        Ok(())
    }

    async fn put_parts(&self, height: u64, parts: Vec<(Part, Bytes)>) -> anyhow::Result<()> {
        self.write(|state| {
            if height < state.floor {
                return;
            }
            for (part, data) in parts {
                state.parts.entry((height, part)).or_insert(data);
            }
        });
        Ok(())
    }

    async fn item(&self, height: u64) -> anyhow::Result<Option<Bytes>> {
        Ok(self.read(|state| state.rows.get(&height).map(|row| row.item.clone())))
    }

    async fn part(&self, height: u64, part: Part) -> anyhow::Result<Option<Bytes>> {
        Ok(self.read(|state| state.parts.get(&(height, part)).cloned()))
    }

    async fn record(
        &self,
        height: u64,
        payload: bool,
    ) -> anyhow::Result<Option<(Bytes, Vec<(Part, Bytes)>)>> {
        Ok(self.read(|state| {
            let item = state.rows.get(&height)?.item.clone();
            let parts = Part::ALL
                .into_iter()
                .filter(|part| payload || *part != Part::Payload)
                .filter(|part| *part != Part::Index)
                .filter_map(|part| Some((part, state.parts.get(&(height, part))?.clone())))
                .collect();
            Some((item, parts))
        }))
    }

    async fn height_of(&self, column: Column, value: &str) -> anyhow::Result<Option<u64>> {
        Ok(self.read(|state| {
            state
                .rows
                .values()
                .find(|row| {
                    let key = match column {
                        Column::Leaf => &row.leaf,
                        Column::Block => &row.block,
                        Column::Payload => &row.payload,
                    };
                    key == value
                })
                .map(|row| row.height)
        }))
    }

    async fn newest(&self) -> anyhow::Result<Option<u64>> {
        Ok(self.read(|state| state.rows.keys().next_back().copied()))
    }

    async fn floor(&self) -> anyhow::Result<u64> {
        Ok(self.read(|state| state.floor))
    }

    async fn missing_items(&self, from: u64, limit: usize) -> anyhow::Result<Vec<Range<u64>>> {
        Ok(self.read(|state| {
            let mut next = from.max(state.floor);
            let mut gaps = Vec::new();
            for &height in state.rows.range(next..).map(|(h, _)| h) {
                if gaps.len() == limit {
                    break;
                }
                if height > next {
                    gaps.push(next..height);
                }
                next = height + 1;
            }
            gaps
        }))
    }

    async fn newest_gap(&self) -> anyhow::Result<Option<Range<u64>>> {
        Ok(self.read(|state| {
            let mut heights = state.rows.range(state.floor..).map(|(&h, _)| h).rev();
            let mut end = heights.next()?;
            for height in heights {
                if height + 1 < end {
                    return Some(height + 1..end);
                }
                end = height;
            }
            (state.floor < end).then_some(state.floor..end)
        }))
    }

    async fn missing_parts(&self, part: Part, from: u64, limit: usize) -> anyhow::Result<Vec<u64>> {
        Ok(self.read(|state| {
            state
                .rows
                .range(from.max(state.floor)..)
                .map(|(&height, _)| height)
                .filter(|height| !state.parts.contains_key(&(*height, part)))
                .take(limit)
                .collect()
        }))
    }

    async fn transaction_position(&self, hash: &str) -> anyhow::Result<Option<(u64, u64)>> {
        for (height, index) in self.indexes(..) {
            if let Some(position) = index?.transactions.iter().position(|tx| tx == hash) {
                return Ok(Some((height, position as u64)));
            }
        }
        Ok(None)
    }

    async fn totals(
        &self,
        heights: RangeInclusive<u64>,
        namespace: Option<u32>,
    ) -> anyhow::Result<Totals> {
        let mut totals = Totals::default();
        for (_, index) in self.indexes(heights) {
            let index = index?;
            match namespace {
                Some(namespace) => {
                    if let Some((_, of)) = index.namespaces.iter().find(|(id, _)| *id == namespace)
                    {
                        totals += *of;
                    }
                },
                None => totals += index.total,
            }
        }
        Ok(totals)
    }

    async fn app_get(&self, table: &TableName, key: &[u8]) -> anyhow::Result<Option<Bytes>> {
        let key = (table.clone(), Bytes::copy_from_slice(key));
        Ok(self.read(|state| state.app.get(&key).cloned()))
    }

    async fn app_entries(
        &self,
        table: &TableName,
        keys: KeyBounds<'_>,
    ) -> anyhow::Result<Vec<(Bytes, Bytes)>> {
        let from = (table.clone(), Bytes::copy_from_slice(keys.from));
        Ok(self.read(|state| {
            state
                .app
                .range(from..)
                .take_while(|((t, key), _)| {
                    t == table && keys.until.is_none_or(|until| &key[..] < until)
                })
                .take(keys.limit)
                .map(|((_, key), value)| (key.clone(), value.clone()))
                .collect()
        }))
    }

    async fn app_write(&self, writes: Vec<AppWrite>) -> anyhow::Result<()> {
        // Not a write to the chain, so not announced.
        apply(&mut self.state.lock().unwrap(), writes);
        Ok(())
    }

    async fn prune_below(&self, height: u64) -> anyhow::Result<()> {
        self.write(|state| {
            state.floor = state.floor.max(height);
            let floor = state.floor;
            state.rows = state.rows.split_off(&floor);
            state.parts = state.parts.split_off(&(floor, Part::Payload));
        });
        Ok(())
    }

    async fn height_before(&self, time: u64) -> anyhow::Result<Option<u64>> {
        Ok(self.read(|state| {
            state
                .rows
                .values()
                .rev()
                .find(|row| row.time < time)
                .map(|row| row.height)
        }))
    }

    async fn oldest_time(&self) -> anyhow::Result<Option<u64>> {
        Ok(self.read(|state| state.rows.values().next().map(|row| row.time)))
    }

    async fn use_payload(&self, commitment: &str) -> anyhow::Result<()> {
        let _uses = self.payload_uses.lock().await;
        let now = crate::unix_time();
        let mut state = self.state.lock().unwrap();
        let used = state
            .payload_uses
            .entry(commitment.to_string())
            .or_default();
        *used = (*used).max(now);
        Ok(())
    }

    async fn unused_payloads(&self, time: u64, limit: usize) -> anyhow::Result<Vec<String>> {
        Ok(self.read(|state| {
            let mut unused: Vec<_> = state
                .payload_uses
                .iter()
                .filter(|(_, used)| **used < time)
                .collect();
            unused.sort_by_key(|(_, used)| **used);
            unused
                .into_iter()
                .take(limit)
                .map(|(commitment, _)| commitment.clone())
                .collect()
        }))
    }

    async fn expire_payload(
        &self,
        commitment: &str,
        time: u64,
        writes: Vec<AppWrite>,
        delete: BoxFuture<'_, anyhow::Result<()>>,
    ) -> anyhow::Result<bool> {
        let _uses = self.payload_uses.lock().await;
        let unused = self.read(|state| {
            state
                .payload_uses
                .get(commitment)
                .is_some_and(|used| *used < time)
        });
        if !unused {
            return Ok(false);
        }
        delete.await?;
        let mut state = self.state.lock().unwrap();
        state.payload_uses.remove(commitment);
        apply(&mut state, writes);
        Ok(true)
    }

    async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool> {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        state.leases.retain(|_, (_, until)| *until > now);
        let held = state
            .leases
            .get(name)
            .is_none_or(|(current, _)| current == holder);
        if held {
            state
                .leases
                .insert(name.to_string(), (holder.to_string(), now + ttl));
        }
        Ok(held)
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conforms() {
        crate::testing::conformance(&MemBackend::default()).await;
    }

    /// Readers follow the chain, which application writes do not change.
    #[tokio::test]
    async fn application_writes_do_not_change_the_chain() {
        let backend = MemBackend::default();
        let mut changes = backend.changes();
        changes.borrow_and_update();
        backend
            .app_write(vec![AppWrite::Put {
                table: TableName::new("a").unwrap(),
                key: Bytes::from_static(b"k"),
                value: Bytes::from_static(b"v"),
            }])
            .await
            .unwrap();
        assert!(!changes.has_changed().unwrap());
        backend.prune_below(1).await.unwrap();
        assert!(changes.has_changed().unwrap());
    }
}
