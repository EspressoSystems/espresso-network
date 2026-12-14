//! Membership in a consensus store, in tables of its own.
//!
//! Each per-epoch part is a table keyed by epoch, the events a table keyed by `(L1 block, log
//! index)`, and how far the events go a row of the table of single values. Membership writes in batches
//! of its own: they need not be atomic with anything else the store holds.

use std::{ops::Bound, sync::Arc};

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use consensus_store::{Batch, KeyRange, Snapshot, Store, Table, key};
use espresso_types::v0_3::EventKey;
use hotshot_types::data::EpochNumber;
use tokio::task::spawn_blocking;

use crate::store::{Backend, Part, Write};

pub(crate) struct Kv<S> {
    store: Arc<S>,
}

/// The key of how far the events go in [`meta_table`].
const EVENTS_UNTIL: &[u8] = b"events-until";

/// The key of the checkpoint's epoch in [`meta_table`].
const CHECKPOINT_EPOCH: &[u8] = b"checkpoint-epoch";

/// The key of the checkpoint in [`meta_table`].
const CHECKPOINT: &[u8] = b"checkpoint";

impl<S: Store> Kv<S> {
    pub(crate) fn new(store: Arc<S>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl<S: Store> Backend for Kv<S> {
    async fn get(&self, part: Part, epoch: EpochNumber) -> anyhow::Result<Option<Bytes>> {
        self.read(move |snapshot| get(snapshot, &table(part), &key::u64(*epoch)))
            .await
    }

    async fn epochs(
        &self,
        part: Part,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<EpochNumber>> {
        // The store keeps only the latest epochs, so reading all keys before `before` is cheap; a
        // snapshot reads ranges in ascending order only.
        let keys = KeyRange::new(Bound::Unbounded, end(before));
        let epochs = self
            .read(move |snapshot| {
                snapshot
                    .range(&table(part), &keys)?
                    .map(|entry| epoch(entry?.0.as_ref()))
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .await?;
        Ok(epochs.into_iter().rev().take(limit).collect())
    }

    async fn values(
        &self,
        part: Part,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, Bytes)>> {
        let keys = KeyRange::new(Bound::Unbounded, end(before));
        self.read(move |snapshot| {
            let entries = snapshot
                .range(&table(part), &keys)?
                .map(|entry| {
                    let (k, v) = entry?;
                    Ok((epoch(k.as_ref())?, v))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok(entries
                .into_iter()
                .rev()
                .take(limit)
                .map(|(epoch, v)| (epoch, Bytes::copy_from_slice(v.as_ref())))
                .collect())
        })
        .await
    }

    async fn checkpoint(&self) -> anyhow::Result<Option<(EpochNumber, Bytes)>> {
        self.read(|snapshot| {
            let Some(epoch) = checkpoint_epoch(snapshot)? else {
                return Ok(None);
            };
            let value = get(snapshot, &meta_table(), CHECKPOINT)?.context("checkpoint missing")?;
            Ok(Some((epoch, value)))
        })
        .await
    }

    async fn events(
        &self,
        from: EventKey,
        to: u64,
        limit: usize,
    ) -> anyhow::Result<(Option<u64>, Vec<(EventKey, Bytes)>)> {
        self.read(move |snapshot| {
            let Some(until) = events_until(snapshot)? else {
                return Ok((None, Vec::new()));
            };
            let last = until.min(to);
            if from.0 > last {
                return Ok((Some(until), Vec::new()));
            }
            let keys = KeyRange::new(
                Bound::Included(Bytes::copy_from_slice(&key::u64_pair(from.0, from.1))),
                Bound::Included(Bytes::copy_from_slice(&key::u64_pair(last, u64::MAX))),
            );
            let events = snapshot
                .range(&events_table(), &keys)?
                .take(limit)
                .map(|entry| {
                    let (k, v) = entry?;
                    let key = key::decode_u64_pair(k.as_ref()).context("malformed event key")?;
                    Ok((key, Bytes::copy_from_slice(v.as_ref())))
                })
                .collect::<anyhow::Result<_>>()?;
            Ok((Some(until), events))
        })
        .await
    }

    async fn write(&self, writes: Vec<Write>) -> anyhow::Result<()> {
        let store = self.store.clone();
        // Applying syncs to disk. What a write depends on is read in the same commit.
        tokio::task::spawn_blocking(move || {
            store.apply_with(|snapshot| anyhow::Ok((batch(snapshot, writes)?, ())))
        })
        .await?
    }
}

impl<S: Store> Kv<S> {
    /// Runs `f` on a snapshot of the store, on a blocking thread.
    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&S::Snapshot<'_>) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let store = self.store.clone();
        spawn_blocking(move || f(&store.snapshot()?)).await?
    }
}

/// The batch that applies `writes` to the store `snapshot` shows.
fn batch(snapshot: &impl Snapshot, writes: Vec<Write>) -> anyhow::Result<Batch> {
    let mut batch = Batch::new();
    for write in writes {
        match write {
            Write::Put(part, epoch, value) => {
                batch.put(&table(part), key::u64(*epoch).to_vec(), value);
            },
            Write::Stake(epoch, stake) => {
                let key = key::u64(*epoch);
                let stored = get(snapshot, &table(Part::Stake), &key)?;
                let value = Write::stake_value(epoch, stored.as_deref(), stake)?;
                batch.put(&table(Part::Stake), key.to_vec(), value);
            },
            Write::DrbInput(input) => {
                let key = key::u64(input.epoch);
                let stored = get(snapshot, &table(Part::DrbInput), &key)?;
                let value = Write::drb_input_value(stored.as_deref(), &input)?;
                batch.put(&table(Part::DrbInput), key.to_vec(), value);
            },
            Write::ForgetBefore(epoch) => {
                for part in Part::ALL {
                    let before = KeyRange::before(key::u64(*epoch).to_vec());
                    batch.delete_range(&table(part), before);
                }
            },
            Write::Clear(part) => {
                batch.drop_table(&table(part));
            },
            Write::Events { events, until } => {
                if events_until(snapshot)? > Some(until) {
                    continue;
                }
                for ((block, index), value) in events {
                    batch.put(&events_table(), key::u64_pair(block, index).to_vec(), value);
                }
                batch.put(&meta_table(), EVENTS_UNTIL, key::u64(until).to_vec());
            },
            Write::Checkpoint {
                expected,
                epoch,
                l1_block,
                value,
            } => {
                Write::check_checkpoint(expected, checkpoint_epoch(snapshot)?)?;
                batch.put(&meta_table(), CHECKPOINT_EPOCH, key::u64(*epoch).to_vec());
                batch.put(&meta_table(), CHECKPOINT, value);
                let after = key::u64_pair(l1_block.saturating_add(1), 0).to_vec();
                batch.delete_range(&events_table(), KeyRange::before(after));
            },
            Write::ClearEvents => {
                batch.drop_table(&events_table());
                batch.delete(&meta_table(), EVENTS_UNTIL);
                batch.delete(&meta_table(), CHECKPOINT_EPOCH);
                batch.delete(&meta_table(), CHECKPOINT);
            },
        }
    }
    Ok(batch)
}

/// The end of the epoch keys before `before`, if any.
fn end(before: Option<EpochNumber>) -> Bound<Bytes> {
    match before {
        Some(epoch) => Bound::Excluded(Bytes::copy_from_slice(&key::u64(*epoch))),
        None => Bound::Unbounded,
    }
}

/// The epoch of a key of a per-epoch table.
fn epoch(key: &[u8]) -> anyhow::Result<EpochNumber> {
    Ok(EpochNumber::new(
        key::decode_u64(key).context("malformed epoch key")?,
    ))
}

fn get(snapshot: &impl Snapshot, table: &Table, key: &[u8]) -> anyhow::Result<Option<Bytes>> {
    Ok(snapshot
        .get(table, key)?
        .map(|value| Bytes::copy_from_slice(value.as_ref())))
}

/// The L1 block up to which every event is stored.
fn events_until(snapshot: &impl Snapshot) -> anyhow::Result<Option<u64>> {
    get(snapshot, &meta_table(), EVENTS_UNTIL)?
        .map(|value| key::decode_u64(&value).context("malformed event mark"))
        .transpose()
}

/// The epoch of the stored checkpoint.
fn checkpoint_epoch(snapshot: &impl Snapshot) -> anyhow::Result<Option<EpochNumber>> {
    get(snapshot, &meta_table(), CHECKPOINT_EPOCH)?
        .map(|value| epoch(&value))
        .transpose()
}

fn table(part: Part) -> Table {
    Table::new(format!("membership-{}", part.name())).expect("a valid table name")
}

fn events_table() -> Table {
    Table::new("membership-events").expect("a valid table name")
}

/// Single values, each under a key of its own.
fn meta_table() -> Table {
    Table::new("membership-meta").expect("a valid table name")
}

#[cfg(test)]
mod tests {
    use consensus_store::mem::MemStore;

    use super::*;
    use crate::MembershipStore;

    #[test]
    fn retains_the_latest_epochs() {
        let store = MembershipStore::kv(Arc::new(MemStore::new()));
        assert_eq!(store.retained, Some(crate::RETAINED_EPOCHS));
    }

    #[tokio::test]
    async fn conforms() {
        crate::store::tests::conformance(|| async {
            MembershipStore::kv(Arc::new(MemStore::new()))
        })
        .await;
    }
}
