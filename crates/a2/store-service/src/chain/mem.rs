//! The chain in memory.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, btree_map::Entry},
    ops::{Range, RangeInclusive},
    sync::Mutex,
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{NamespaceId, Transaction};
use hotshot_types::data::BlockNumber;
use store_api::{
    Bounds, HeightTotals, Lookup, Missing, Order, Part, PayloadIndex, RangeTotals, TableSize,
    TransactionPlace, TransactionRank,
};
use tokio::{sync::watch, time::Instant};

use super::backend::{Backend, Limit, Read, Row, seconds_up};

#[derive(Debug)]
pub(crate) struct Mem {
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

#[derive(Debug, Default)]
struct State {
    rows: BTreeMap<BlockNumber, Row>,
    parts: BTreeMap<(BlockNumber, Part), Bytes>,

    /// The [`Part::Index`] of each height that has one.
    ///
    /// `parts` holds it as an empty marker.
    indexes: BTreeMap<BlockNumber, PayloadIndex>,

    floor: BlockNumber,

    /// The holder of each lease, and until when.
    leases: BTreeMap<String, (String, Instant)>,
}

impl Default for Mem {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changes: watch::channel(0).0,
        }
    }
}

#[async_trait]
impl Backend for Mem {
    async fn put(
        &self,
        height: BlockNumber,
        row: Option<Row>,
        parts: Vec<(Part, Bytes)>,
    ) -> anyhow::Result<()> {
        self.write(|state| {
            if height < state.floor {
                return Ok(false);
            }
            // Decoded before anything is written, so that a write fails whole.
            let mut index = None;
            for (part, data) in &parts {
                if *part == Part::Index && !state.parts.contains_key(&(height, Part::Index)) {
                    let decoded: PayloadIndex = store_api::encoding::decode(data)?;
                    decoded.locations()?;
                    index = Some(decoded);
                }
            }
            let mut changed = false;
            if let Some(row) = row
                && let Entry::Vacant(entry) = state.rows.entry(height)
            {
                entry.insert(row);
                changed = true;
            }
            for (part, data) in parts {
                let data = if part == Part::Index {
                    Bytes::new()
                } else {
                    data
                };
                if let Entry::Vacant(entry) = state.parts.entry((height, part)) {
                    entry.insert(data);
                    changed = true;
                }
            }
            if let Some(index) = index {
                state.indexes.insert(height, index);
            }
            Ok(changed)
        })
    }

    async fn prune_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        self.write(|state| {
            if height <= state.floor {
                return Ok(false);
            }
            state.floor = height;
            state.rows = state.rows.split_off(&height);
            state.parts = state.parts.split_off(&(height, Part::ALL[0]));
            state.indexes = state.indexes.split_off(&height);
            Ok(true)
        })
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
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
            let lease = (holder.to_string(), now + ttl);
            state.leases.insert(name.to_string(), lease);
        }
        Ok(held)
    }

    async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        Ok(Vec::new())
    }

    async fn read_range(
        &self,
        heights: Range<BlockNumber>,
        parts: &[Part],
        limit: Limit,
    ) -> anyhow::Result<Vec<Read>> {
        if heights.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.read_state(|state| {
            let mut reads = Vec::new();
            let mut bytes = 0;
            for (&height, row) in state.rows.range(heights) {
                let found = Part::ALL
                    .into_iter()
                    .filter(|part| parts.contains(part))
                    .filter_map(|part| Some((part, state.parts.get(&(height, part))?.clone())))
                    .collect();
                let read = Read {
                    height,
                    item: row.item.clone(),
                    parts: found,
                };
                bytes += read.len();
                reads.push(read);
                if limit.reached(reads.len() as u64, bytes) {
                    break;
                }
            }
            reads
        }))
    }

    async fn find(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>> {
        Ok(self.read_state(|state| {
            let mut rows = state.rows.iter();
            let found = match *lookup {
                Lookup::BlockHash(hash) => rows.find(|(_, row)| row.block_hash == hash),
                Lookup::Header(header) => rows.find(|(_, row)| row.header == header),
                Lookup::Payload(payload) => rows.find(|(_, row)| row.payload == payload),
                Lookup::Before(time) => {
                    let time = seconds_up(time);
                    rows.rev().find(|(_, row)| row.time < time)
                },
                Lookup::Cert2From(from) => {
                    return state
                        .parts
                        .range((from, Part::Cert2)..)
                        .map(|(&key, _)| key)
                        .find(|&(height, part)| {
                            part == Part::Cert2 && state.rows.contains_key(&height)
                        })
                        .map(|(height, _)| height);
                },
            };
            found.map(|(&height, _)| height)
        }))
    }

    async fn bounds(&self) -> anyhow::Result<Bounds> {
        Ok(self.read_state(|state| Bounds {
            floor: state.floor,
            newest: state.rows.keys().next_back().copied(),
        }))
    }

    async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>> {
        Ok(self.read_state(|state| {
            let start = within.start.max(state.floor);
            let mut runs = match what {
                Missing::Item => {
                    let newest = state.rows.keys().next_back().copied();
                    let end = within.end.min(newest.unwrap_or(start)).max(start);
                    let mut runs = Vec::new();
                    let mut next = start;
                    for &height in state.rows.range(start..end).map(|(height, _)| height) {
                        if height > next {
                            runs.push(next..height);
                        }
                        next = height + 1;
                    }
                    if next < end {
                        runs.push(next..end);
                    }
                    runs
                },
                Missing::Part(part) => {
                    let end = within.end.max(start);
                    let mut runs: Vec<Range<BlockNumber>> = Vec::new();
                    for (&height, _) in state.rows.range(start..end) {
                        if state.parts.contains_key(&(height, part)) {
                            continue;
                        }
                        match runs.last_mut() {
                            Some(run) if run.end == height => run.end = height + 1,
                            _ => runs.push(height..height + 1),
                        }
                    }
                    runs
                },
            };
            if order == Order::NewestFirst {
                runs.reverse();
            }
            runs.truncate(limit);
            runs
        }))
    }

    async fn find_transaction(
        &self,
        hash: Commitment<Transaction>,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        Ok(self.read_state(|state| {
            state.indexes.iter().find_map(|(&height, index)| {
                state.rows.get(&height)?;
                let position = index.transactions.iter().position(|tx| *tx == hash)? as u64;
                Some(TransactionPlace {
                    hash,
                    height,
                    position,
                    location: index.location(position)?,
                })
            })
        }))
    }

    async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        Ok(self.read_state(|state| {
            state.rows.get(&height)?;
            let index = state.indexes.get(&height)?;
            Some(TransactionPlace {
                hash: *index.transactions.get(usize::try_from(position).ok()?)?,
                height,
                position,
                location: index.location(position)?,
            })
        }))
    }

    async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        Ok(self.read_state(|state| {
            let (Some(_), Some(index)) = (state.rows.get(&height), state.indexes.get(&height))
            else {
                return Vec::new();
            };
            (from..index.transactions.len() as u64)
                .filter_map(|position| {
                    let location = index.location(position)?;
                    let wanted = namespace.is_none_or(|ns| location.namespace == ns);
                    wanted.then_some(TransactionPlace {
                        hash: index.transactions[position as usize],
                        height,
                        position,
                        location,
                    })
                })
                .take(limit)
                .collect()
        }))
    }

    async fn transactions_before(
        &self,
        at: Option<TransactionRank>,
        namespace: Option<NamespaceId>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        Ok(self.read_state(|state| {
            let ranked = state.ranked(|place| {
                namespace.is_none_or(|namespace| place.location.namespace == namespace)
                    && at.is_none_or(|at| TransactionRank::of(place) <= at)
            });
            ranked.take(limit).collect()
        }))
    }

    async fn transactions_with_hash(
        &self,
        hash: Commitment<Transaction>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        Ok(self.read_state(|state| {
            let ranked = state.ranked(|place| place.hash == hash);
            ranked.take(limit).collect()
        }))
    }

    async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>> {
        Ok(self.read_state(|state| {
            state.rows.get(&height)?;
            let index = state.indexes.get(&height)?;
            Some(HeightTotals {
                namespaces: index.namespaces.clone(),
                refused: index.refused.is_some(),
            })
        }))
    }

    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals> {
        Ok(self.read_state(|state| {
            let mut range = RangeTotals::default();
            if heights.is_empty() {
                return range;
            }
            let totals = &mut range.totals;
            let indexes = state.indexes.range(heights);
            for (_, index) in indexes.filter(|(height, _)| state.rows.contains_key(height)) {
                range.refused += u64::from(index.refused.is_some());
                match namespace {
                    Some(namespace) => {
                        let of = index.namespaces.iter().find(|(id, _)| *id == namespace);
                        if let Some((_, of)) = of {
                            *totals += *of;
                        }
                    },
                    None => *totals += index.total,
                }
            }
            range
        }))
    }
}

impl Mem {
    /// Applies `f`, which tells whether it changed anything, and announces a change.
    fn write(&self, f: impl FnOnce(&mut State) -> anyhow::Result<bool>) -> anyhow::Result<()> {
        let changed = f(&mut self.state.lock().unwrap())?;
        if changed {
            self.changes.send_modify(|n| *n += 1);
        }
        Ok(())
    }

    fn read_state<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.state.lock().unwrap())
    }
}

impl State {
    /// The places of the indexed transactions of the heights with a row that `wanted` keeps,
    /// latest first in the order of their rank.
    fn ranked<'a>(
        &'a self,
        wanted: impl Fn(&TransactionPlace) -> bool + 'a,
    ) -> impl Iterator<Item = TransactionPlace> + 'a {
        let indexed = self.indexes.iter().rev();
        let indexed = indexed.filter(|(height, _)| self.rows.contains_key(height));
        indexed
            .flat_map(|(&height, index)| {
                let mut places: Vec<_> = (0..index.transactions.len() as u64)
                    .filter_map(|position| {
                        Some(TransactionPlace {
                            hash: index.transactions[position as usize],
                            height,
                            position,
                            location: index.location(position)?,
                        })
                    })
                    .collect();
                places.sort_by_key(|place| Reverse(TransactionRank::of(place)));
                places
            })
            .filter(move |place| wanted(place))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn conforms() {
        crate::chain::conformance::conformance(|| async { Mem::default() }).await;
    }
}
