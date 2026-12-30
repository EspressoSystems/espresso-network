// Copyright (c) 2022 Espresso Systems (espressosys.com)
// This file is part of the HotShot Query Service library.
//
// This program is free software: you can redistribute it and/or modify it under the terms of the GNU
// General Public License as published by the Free Software Foundation, either version 3 of the
// License, or (at your option) any later version.
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
// even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
// General Public License for more details.
// You should have received a copy of the GNU General Public License along with this program. If not,
// see <https://www.gnu.org/licenses/>.

//! Deletion of the signatures of old SLH-DSA certificates.
//!
//! The filesystem storage is an append-only log, so it has no counterpart to this.

use std::{
    cmp::{max, min},
    time::Duration,
};

use anyhow::{Context, ensure};
use hotshot_metrics::{Gauge, Metrics};
use hotshot_types::{
    data::digest_form::HasDigestForm,
    slh_dsa::{ConsensusParameterSet, ParameterSet},
    traits::node_implementation::NodeType,
    utils::epoch_from_block_number,
};
use tokio::time::sleep;

use super::{
    SqlStorage,
    transaction::{Prune, Transaction, TransactionMode, query, query_as},
    with_retries,
};
use crate::{
    Header, Payload,
    availability::{Certificate2, QueryableHeader, QueryablePayload},
    data_source::{
        VersionedDataSource,
        storage::{
            UpdateAvailabilityStorage,
            pruning::{PrunedHeightStorage, StrippedHeight},
        },
        update::Transaction as _,
    },
};

/// Blocks per transaction. The certificates of one block can take over 5 MB, and consensus shares
/// the write lock on SQLite.
const BATCH_BLOCKS: u64 = 10;

/// The pause between two transactions.
const BATCH_PAUSE: Duration = Duration::from_millis(250);

/// Which certificates keep their signatures.
#[derive(Clone, Copy, Debug)]
pub struct StripCfg {
    /// The number of blocks in an epoch.
    pub epoch_height: u64,
    /// How many completed epochs before the current one keep their signatures. The current epoch
    /// always does.
    pub retained_epochs: u64,
}

impl StripCfg {
    /// The last epoch to strip when the newest block is at `height`, or 0 if there is none yet.
    fn last_stripped_epoch(&self, height: u64) -> u64 {
        epoch_from_block_number(height, self.epoch_height)
            .saturating_sub(1)
            .saturating_sub(self.retained_epochs)
    }
}

#[derive(Clone, Debug)]
pub(super) struct StripMetrics {
    height: Box<dyn Gauge>,
    missing_cert2_height: Box<dyn Gauge>,
}

impl StripMetrics {
    pub(super) fn new(metrics: &(impl Metrics + ?Sized)) -> Self {
        Self {
            height: metrics.create_gauge("height".into(), None),
            missing_cert2_height: metrics.create_gauge("missing_cert2_height".into(), None),
        }
    }
}

impl SqlStorage {
    /// Delete the signatures of the SLH-DSA certificates in every epoch older than `cfg` retains.
    ///
    /// The leaves there stay in digest form, with the same hashes. The cert2s are deleted, except
    /// the cert2 of the last block of each epoch: it stays whole and proves the epoch. Certificates
    /// with BLS signatures stay as they are.
    ///
    /// An epoch without a whole cert2 for its last block is not touched, nor is any later one, and
    /// the height of that block is returned.
    ///
    /// Each batch is one transaction that also moves the stripped height, so a run that is
    /// interrupted resumes where it stopped.
    ///
    /// On Postgres a write that began before a batch does not see the new stripped height, and can
    /// commit signatures below it after the batch. Each run first deletes the ones that such writes
    /// left. Until then they are only extra data, as they come with their certificates.
    pub async fn strip_signatures(&self, cfg: &StripCfg) -> anyhow::Result<Option<u64>> {
        let missing = self.strip_epochs(cfg).await?;
        let gauge = &self.strip_metrics.missing_cert2_height;
        gauge.set(missing.unwrap_or(0) as usize);
        Ok(missing)
    }

    /// Store `cert2`, which a peer sent, as the one that proves the epoch that ends at `height`.
    ///
    /// It replaces a stored one without signatures. One that is not whole is an error.
    pub async fn store_epoch_end_cert2<Types>(
        &self,
        height: u64,
        cert2: Certificate2<Types>,
    ) -> anyhow::Result<()>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        ensure!(
            cert2.data.block_number == height,
            "the cert2 is for block {}",
            cert2.data.block_number
        );
        ensure!(
            cert2.signatures.is_some() && !cert2.has_digest_form(),
            "the cert2 has no signatures"
        );
        with_retries(
            "storing the cert2 of the last block of an epoch",
            || async {
                let mut tx = self.write().await?;
                tx.insert_cert2(height, cert2.clone()).await?;
                tx.commit().await
            },
        )
        .await
    }

    async fn strip_epochs(&self, cfg: &StripCfg) -> anyhow::Result<Option<u64>> {
        ensure!(cfg.epoch_height > 0, "stripping signatures needs epochs");
        let stripped = self.load_stripped_height(cfg.epoch_height).await?;
        if let Some(stripped) = stripped {
            self.strip_leftovers(stripped).await?;
        }
        let Some((mut from, newest)) = self.heights_to_strip(stripped).await? else {
            return Ok(None);
        };
        let first_height = stripped.map_or_else(
            || (epoch_from_block_number(from, cfg.epoch_height) - 1) * cfg.epoch_height + 1,
            |stripped| stripped.first_height,
        );
        loop {
            let epoch = epoch_from_block_number(from, cfg.epoch_height);
            if epoch > cfg.last_stripped_epoch(newest) {
                return Ok(None);
            }
            let last = epoch * cfg.epoch_height;
            if !self.read().await?.has_whole_cert2(last).await? {
                return Ok(Some(last));
            }
            tracing::info!(epoch, from, last, "deleting the signatures of an epoch");
            let stripped = StrippedHeight {
                first_height,
                height: last,
                epoch_height: cfg.epoch_height,
            };
            self.strip_blocks(from, stripped).await?;
            from = last + 1;
        }
    }

    async fn load_stripped_height(
        &self,
        epoch_height: u64,
    ) -> anyhow::Result<Option<StrippedHeight>> {
        let Some(stripped) = self.read().await?.load_stripped_height().await? else {
            return Ok(None);
        };
        self.strip_metrics.height.set(stripped.height as usize);
        // The cert2s kept so far are the ones that end an epoch of the recorded length.
        ensure!(
            stripped.epoch_height == epoch_height,
            "signatures were stripped with {} blocks in an epoch, not {epoch_height}",
            stripped.epoch_height
        );
        Ok(Some(stripped))
    }

    /// The first height that may have signatures to delete and the height of the newest block, or
    /// `None` if there are no signatures.
    async fn heights_to_strip(
        &self,
        stripped: Option<StrippedHeight>,
    ) -> anyhow::Result<Option<(u64, u64)>> {
        let mut tx = self.read().await?;
        let pruned = tx.load_pruned_height().await?;
        let Some(stripped) = stripped else {
            // The certificates before the first signatures are BLS ones, or were never here.
            return tx
                .signed_heights(pruned.map_or(1, |height| height + 1))
                .await;
        };
        let from = max(Some(stripped.height), pruned).map_or(1, |height| height + 1);
        let heights = tx.signed_heights(from).await?;
        Ok(heights.map(|(_, newest)| (from, newest)))
    }

    /// Delete what a write that overlapped an earlier batch stored below its stripped height.
    async fn strip_leftovers(&self, stripped: StrippedHeight) -> anyhow::Result<()> {
        let from = stripped.first_height;
        let mut tx = self.read().await?;
        let Some(height) = tx.first_height_with_rows(from, stripped).await? else {
            return Ok(());
        };
        drop(tx);
        tracing::info!(height, "deleting signatures stored during an earlier batch");
        self.strip_blocks(height, stripped).await
    }

    /// Strip the blocks from height `from` on, until `target` is the stripped height.
    ///
    /// Heights without anything to delete take no batch and no pause, as a node that fetched old
    /// blocks from stripped peers has millions of them.
    async fn strip_blocks(&self, from: u64, target: StrippedHeight) -> anyhow::Result<()> {
        let mut from = from;
        while from <= target.height {
            let mut tx = self.read().await?;
            let first = tx.first_height_with_rows(from, target).await?;
            drop(tx);
            let stripped = StrippedHeight {
                height: first.map_or(target.height, |first| {
                    min(first + BATCH_BLOCKS - 1, target.height)
                }),
                ..target
            };
            let stored =
                with_retries("deleting signatures", || self.strip_batch(from, stripped)).await?;
            self.strip_metrics.height.set(stored as usize);
            if first.is_some() {
                with_retries("vacuuming deleted signatures", || {
                    self.vacuum(self.vacuum_pages())
                })
                .await?;
                sleep(BATCH_PAUSE).await;
            }
            from = stripped.height + 1;
        }
        Ok(())
    }

    /// Strip one batch, and return the stripped height after it.
    async fn strip_batch(&self, from: u64, stripped: StrippedHeight) -> anyhow::Result<u64> {
        let mut tx = self
            .prune_write()
            .await
            .context("opening transaction to delete signatures")?;
        tx.strip_batch(from, stripped).await?;
        let stored = tx.save_stripped_height(stripped).await?;
        tx.commit().await.context("committing deleted signatures")?;
        Ok(stored)
    }
}

/// The start of the value of an SLH-DSA certificate in the JSON of a row, which has the digest form.
const DIGEST_TAG: &str = ConsensusParameterSet::CERTIFICATE_DIGEST_TAG;

impl Transaction<Prune> {
    /// Delete the signatures and cert2s from height `from` on that are deleted once `stripped` is
    /// the stripped height.
    ///
    /// The signatures go first. On Postgres each statement sees what was committed before it, so a
    /// cert2 that is stored between the two may stay, but only with its signatures. Without them it
    /// would prove nothing, and a reader that looks for the earliest cert2 would find it before the
    /// whole one that ends the epoch.
    async fn strip_batch(&mut self, from: u64, stripped: StrippedHeight) -> anyhow::Result<()> {
        let signatures = query(
            "DELETE FROM certificate_signatures WHERE height >= $1 AND height <= $2
             AND (source <> 'cert2' OR height % $3 <> 0)",
        )
        .bind(from as i64)
        .bind(stripped.height as i64)
        .bind(stripped.epoch_height as i64)
        .execute(self.as_mut())
        .await
        .context("deleting certificate signatures")?;
        let cert2s = query(
            "DELETE FROM cert2 WHERE height >= $1 AND height <= $2 AND height % $3 <> 0
             AND CAST(data AS TEXT) LIKE $4",
        )
        .bind(from as i64)
        .bind(stripped.height as i64)
        .bind(stripped.epoch_height as i64)
        .bind(format!("%{DIGEST_TAG}%"))
        .execute(self.as_mut())
        .await
        .context("deleting cert2s")?;
        tracing::debug!(
            from,
            to = stripped.height,
            cert2s = cert2s.rows_affected(),
            signatures = signatures.rows_affected(),
            "stripped signatures"
        );
        Ok(())
    }
}

impl<Mode: TransactionMode> Transaction<Mode> {
    /// The lowest height from `from` on with a row that is deleted once `stripped` is the stripped
    /// height.
    async fn first_height_with_rows(
        &mut self,
        from: u64,
        stripped: StrippedHeight,
    ) -> anyhow::Result<Option<u64>> {
        let (signatures, cert2) = query_as::<(Option<i64>, Option<i64>)>(
            "SELECT (SELECT MIN(height) FROM certificate_signatures
                      WHERE height >= $1 AND height <= $2
                        AND (source <> 'cert2' OR height % $3 <> 0)),
                    (SELECT MIN(height) FROM cert2
                      WHERE height >= $1 AND height <= $2 AND height % $3 <> 0
                        AND CAST(data AS TEXT) LIKE $4)",
        )
        .bind(from as i64)
        .bind(stripped.height as i64)
        .bind(stripped.epoch_height as i64)
        .bind(format!("%{DIGEST_TAG}%"))
        .fetch_one(self.as_mut())
        .await
        .context("looking for signatures to delete")?;
        Ok(signatures
            .into_iter()
            .chain(cert2)
            .min()
            .map(|height| height as u64))
    }

    /// The lowest height at or above `from` with signatures and the height of the newest block, if
    /// there are both.
    async fn signed_heights(&mut self, from: u64) -> anyhow::Result<Option<(u64, u64)>> {
        let (first, newest) = query_as::<(Option<i64>, Option<i64>)>(
            "SELECT (SELECT MIN(height) FROM certificate_signatures WHERE height >= $1),
                    (SELECT MAX(height) FROM header)",
        )
        .bind(from as i64)
        .fetch_one(self.as_mut())
        .await
        .context("finding signatures to delete")?;
        Ok(first
            .zip(newest)
            .map(|(first, newest)| (first as u64, newest as u64)))
    }

    /// Whether the cert2 at `height` is stored with its signatures.
    async fn has_whole_cert2(&mut self, height: u64) -> anyhow::Result<bool> {
        let whole = query_as::<(i64,)>(
            "SELECT height FROM cert2 WHERE height = $1
             AND (CAST(data AS TEXT) NOT LIKE $2
                  OR EXISTS (SELECT 1 FROM certificate_signatures AS s
                             WHERE s.height = cert2.height AND s.source = 'cert2'))",
        )
        .bind(height as i64)
        .bind(format!("%{DIGEST_TAG}%"))
        .fetch_optional(self.as_mut())
        .await
        .with_context(|| format!("looking up the cert2 at height {height}"))?;
        Ok(whole.is_some())
    }
}

#[cfg(test)]
mod test {
    use hotshot_types::{data::strip::StripSignatures, traits::signature_key::SchemeId};
    use pretty_assertions::assert_eq;
    use tokio::{spawn, time::timeout};

    use super::{
        super::{Backend as _, Db, DbKind, testing::TmpDb},
        *,
    };
    use crate::{
        availability::LeafId,
        data_source::storage::{
            AvailabilityStorage, NodeStorage, StorageConnectionType,
            pruning::{PrunerCfg, PrunerConfig},
        },
        testing::{
            chain::{MockBlock, MockChain, NUM_NODES},
            mocks::MockTypes,
        },
    };

    const EPOCH_HEIGHT: u64 = 5;

    /// The second block of the fourth epoch.
    const TIP: u64 = 17;

    fn retaining(retained_epochs: u64) -> StripCfg {
        StripCfg {
            epoch_height: EPOCH_HEIGHT,
            retained_epochs,
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_epochs_outside_the_window_are_stripped() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        assert_stripped_to(&storage, &chain, None).await;

        for (retained, stripped) in [(3, None), (2, Some(5)), (1, Some(10)), (1, Some(10))] {
            let missing = storage.strip_signatures(&retaining(retained)).await;
            assert_eq!(missing.unwrap(), None);
            assert_stripped_to(&storage, &chain, stripped).await;
        }
        assert_eq!(gauge(&storage, "height"), 10);
    }

    /// The epoch of the newest block is the current one, also when that block ends it.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_the_current_epoch_is_never_stripped() {
        for (tip, stripped) in [(15, 10), (16, 15)] {
            let db = TmpDb::init().await;
            let chain = chain_to(tip, SchemeId::SlhDsa).await;
            let storage = storage_with(&db, chain.blocks()).await;
            store_cert2s(&storage, &chain, 1..=tip).await;

            let missing = storage.strip_signatures(&retaining(0)).await.unwrap();
            assert_eq!(missing, None);
            assert_stripped_to(&storage, &chain, Some(stripped)).await;
        }
    }

    /// Without a whole cert2 for its last block, nothing would prove an epoch once it is stripped.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_a_missing_boundary_cert2_stops_the_run() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, (1..=TIP).filter(|height| *height != 10)).await;
        let before = signature_rows(&storage, 6).await;

        let missing = storage.strip_signatures(&retaining(0)).await.unwrap();
        assert_eq!(missing, Some(10));
        assert_eq!(gauge(&storage, "missing_cert2_height"), 10);

        // One in digest form does not prove the epoch either.
        let boundary = chain.cert2(&chain.blocks()[10]).unwrap();
        store_cert2(&storage, 10, boundary.strip_signatures().0).await;
        let missing = storage.strip_signatures(&retaining(0)).await.unwrap();
        assert_eq!(missing, Some(10));
        assert_eq!(stripped_height(&storage).await, Some(5));
        assert_eq!(signature_rows(&storage, 6).await, before);

        store_cert2s(&storage, &chain, [10]).await;
        let missing = storage.strip_signatures(&retaining(0)).await.unwrap();
        assert_eq!(missing, None);
        assert_eq!(gauge(&storage, "missing_cert2_height"), 0);
        assert_stripped_to(&storage, &chain, Some(15)).await;
    }

    /// A batch either deletes signatures and moves the stripped height, or does neither. The next
    /// run goes on from there.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_an_interrupted_run_resumes() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        let to = |height| StrippedHeight {
            first_height: 1,
            height,
            epoch_height: EPOCH_HEIGHT,
        };

        let mut tx = storage.prune_write().await.unwrap();
        tx.strip_batch(1, to(7)).await.unwrap();
        tx.save_stripped_height(to(7)).await.unwrap();
        drop(tx);
        assert_stripped_to(&storage, &chain, None).await;

        storage.strip_batch(1, to(7)).await.unwrap();
        assert_stripped_to(&storage, &chain, Some(7)).await;

        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        storage.strip_signatures(&retaining(1)).await.unwrap();
        assert_stripped_to(&storage, &chain, Some(10)).await;
    }

    /// A write that began before a batch may commit rows of the batch's blocks while the batch runs.
    /// They come with their signatures, and the next run deletes them.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_a_write_that_overlaps_a_batch_is_stripped_later() {
        if Db::KIND == DbKind::Sqlite {
            // A batch and a write wait for each other from their start.
            return;
        }
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let blocks = chain.blocks();
        let without_7 = [&blocks[..7], &blocks[8..]].concat();
        let storage = storage_with(&db, &without_7).await;
        store_cert2s(&storage, &chain, (1..=TIP).filter(|height| *height != 7)).await;
        assert_eq!(storage.strip_signatures(&retaining(2)).await.unwrap(), None);

        // The write reads the stripped height, which is 5, and stores block 7.
        let mut write = storage.write().await.unwrap();
        write.insert_leaf_range([&blocks[7].leaf]).await.unwrap();
        let cert2 = chain.cert2(&blocks[7]).unwrap();
        write.insert_cert2(7, cert2.clone()).await.unwrap();

        // It commits while the batch waits for a lock to delete the cert2s.
        let mut lock = storage.write().await.unwrap();
        query("SELECT height FROM cert2 WHERE height = 8 FOR UPDATE")
            .execute(lock.as_mut())
            .await
            .unwrap();
        let run = spawn({
            let storage = storage.clone();
            async move { storage.strip_signatures(&retaining(1)).await }
        });
        wait_for_blocked_delete(&storage).await;
        write.commit().await.unwrap();
        lock.revert().await;
        assert_eq!(run.await.unwrap().unwrap(), None);

        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_earliest_cert2(6).await.unwrap(), Some(cert2));
        drop(tx);
        assert_eq!(storage.strip_signatures(&retaining(1)).await.unwrap(), None);
        assert_stripped_to(&storage, &chain, Some(10)).await;
    }

    /// The same when the write commits after the batch, which takes no more than a slow write.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_a_write_that_outlasts_a_batch_is_stripped_later() {
        if Db::KIND == DbKind::Sqlite {
            return;
        }
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let blocks = chain.blocks();
        let storage = storage_with(&db, &[&blocks[..7], &blocks[8..]].concat()).await;
        store_cert2s(&storage, &chain, (1..=TIP).filter(|height| *height != 7)).await;

        let mut write = storage.write().await.unwrap();
        write.insert_leaf_range([&blocks[7].leaf]).await.unwrap();
        let cert2 = chain.cert2(&blocks[7]).unwrap();
        write.insert_cert2(7, cert2).await.unwrap();
        assert_eq!(storage.strip_signatures(&retaining(0)).await.unwrap(), None);
        write.commit().await.unwrap();
        assert!(
            signature_rows(&storage, 7)
                .await
                .iter()
                .any(|row| row.0 == 7)
        );

        assert_eq!(storage.strip_signatures(&retaining(0)).await.unwrap(), None);
        assert_stripped_to(&storage, &chain, Some(15)).await;
    }

    /// Blocks without anything to delete do not cost a pause each: at 10 blocks for a pause, the
    /// epoch here takes over four minutes.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_blocks_without_signatures_are_skipped() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let target = StrippedHeight {
            first_height: 1,
            height: 10_000,
            epoch_height: 10_000,
        };
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        store_cert2(&storage, 5_000, chain.cert2(&chain.blocks()[7]).unwrap()).await;
        timeout(Duration::from_secs(60), storage.strip_blocks(1, target))
            .await
            .expect("skips the blocks without signatures")
            .unwrap();

        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_stripped_height().await.unwrap(), Some(target));
        drop(tx);
        assert_eq!(signature_rows(&storage, 0).await, []);
    }

    /// Epochs with BLS signatures, which come first, keep every row.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_bls_certificates_are_not_stripped() {
        let db = TmpDb::init().await;
        let bls = chain_to(TIP, SchemeId::Bls).await;
        let slh_dsa = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, &bls.blocks()[..=5]).await;
        store_cert2s(&storage, &bls, 1..=5).await;
        storage.strip_signatures(&retaining(0)).await.unwrap();
        assert_eq!(stripped_height(&storage).await, None);

        store_leaves(&storage, &slh_dsa.blocks()[6..]).await;
        store_cert2s(&storage, &slh_dsa, 6..=TIP).await;
        // The first cert2 of the epoch has BLS signatures as well.
        store_cert2s(&storage, &bls, [6]).await;
        storage.strip_signatures(&retaining(1)).await.unwrap();

        assert_eq!(stripped_height(&storage).await, Some(10));
        let mut tx = storage.read().await.unwrap();
        for height in 1..=6 {
            let block = &bls.blocks()[height as usize];
            let cert2 = tx.load_cert2(height).await.unwrap();
            assert_eq!(cert2, bls.cert2(block));
        }
        for block in &bls.blocks()[1..=5] {
            let id = LeafId::Number(block.height() as usize);
            assert_eq!(tx.get_leaf(id).await.unwrap(), block.leaf);
        }
        for height in 7..10 {
            let cert2: Option<Certificate2<MockTypes>> = tx.load_cert2(height).await.unwrap();
            assert_eq!(cert2, None);
        }
    }

    /// The pruner deletes everything up to its height, with the cert2s stripping kept. The next run
    /// starts above that height, even within an epoch.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_stripping_and_pruning() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let mut storage = storage_with(&db, chain.blocks()).await;
        storage.set_pruning_config(Default::default());
        store_cert2s(&storage, &chain, 1..=TIP).await;

        storage.strip_signatures(&retaining(2)).await.unwrap();
        assert_eq!(stripped_height(&storage).await, Some(5));
        storage
            .prune_data_batch(&PrunerCfg::default(), 12)
            .await
            .unwrap();
        let mut tx = storage.read().await.unwrap();
        let earliest = tx.load_earliest_cert2(0).await.unwrap();
        assert_eq!(earliest, chain.cert2(&chain.blocks()[13]));
        drop(tx);
        assert_eq!(
            signature_rows(&storage, 0).await,
            signature_rows(&storage, 13).await
        );

        storage.strip_signatures(&retaining(0)).await.unwrap();
        assert_eq!(stripped_height(&storage).await, Some(15));
        let mut tx = storage.read().await.unwrap();
        for block in &chain.blocks()[13..=15] {
            let id = LeafId::Number(block.height() as usize);
            let leaf = tx.get_leaf(id).await.unwrap();
            assert_eq!(leaf, block.leaf.clone().into_digest_form());
            let cert2 = tx.load_cert2(block.height()).await.unwrap();
            assert_eq!(cert2, chain.cert2(block).filter(|_| block.height() == 15));
        }
        drop(tx);

        // Everything outside the window is pruned already, so there is nothing to strip.
        storage
            .prune_data_batch(&PrunerCfg::default(), 16)
            .await
            .unwrap();
        let missing = storage.strip_signatures(&retaining(0)).await.unwrap();
        assert_eq!(missing, None);
        assert_eq!(stripped_height(&storage).await, Some(15));
    }

    /// The kept cert2s are the ones that end an epoch of the length that was used so far.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_another_epoch_height_is_an_error() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        storage.strip_signatures(&retaining(1)).await.unwrap();

        let cfg = StripCfg {
            epoch_height: 4,
            retained_epochs: 0,
        };
        storage.strip_signatures(&cfg).await.unwrap_err();
        assert_stripped_to(&storage, &chain, Some(10)).await;
    }

    /// Waits until a `DELETE FROM cert2` waits for a lock.
    async fn wait_for_blocked_delete(storage: &SqlStorage) {
        timeout(Duration::from_secs(30), async {
            loop {
                let mut tx = storage.read().await.unwrap();
                let (blocked,) = query_as::<(i64,)>(
                    "SELECT COUNT(*) FROM pg_stat_activity
                     WHERE wait_event_type = 'Lock' AND query LIKE 'DELETE FROM cert2%'",
                )
                .fetch_one(tx.as_mut())
                .await
                .unwrap();
                if blocked > 0 {
                    return;
                }
                drop(tx);
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the batch did not reach the lock");
    }

    async fn chain_to(tip: u64, scheme: SchemeId) -> MockChain {
        let mut chain = MockChain::signed(NUM_NODES, EPOCH_HEIGHT, scheme).await;
        chain.push_empty(tip as usize).await;
        chain
    }

    /// Storage with the leaves of `blocks`.
    async fn storage_with(db: &TmpDb, blocks: &[MockBlock]) -> SqlStorage {
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        store_leaves(&storage, blocks).await;
        storage
    }

    async fn store_leaves(storage: &SqlStorage, blocks: &[MockBlock]) {
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf_range(blocks.iter().map(|block| &block.leaf))
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn store_cert2s(
        storage: &SqlStorage,
        chain: &MockChain,
        heights: impl IntoIterator<Item = u64>,
    ) {
        for height in heights {
            let cert2 = chain.cert2(&chain.blocks()[height as usize]).unwrap();
            store_cert2(storage, height, cert2).await;
        }
    }

    async fn store_cert2(storage: &SqlStorage, height: u64, cert2: Certificate2<MockTypes>) {
        let mut tx = storage.write().await.unwrap();
        tx.insert_cert2(height, cert2).await.unwrap();
        tx.commit().await.unwrap();
    }

    /// Asserts that the certificates up to `stripped`, and no others, have lost their signatures,
    /// except the cert2 of the last block of each epoch.
    async fn assert_stripped_to(storage: &SqlStorage, chain: &MockChain, stripped: Option<u64>) {
        assert_eq!(stripped_height(storage).await, stripped);
        let is_stripped = |height: u64| stripped.is_some_and(|stripped| height <= stripped);
        let mut tx = storage.read().await.unwrap();
        for block in &chain.blocks()[1..] {
            let height = block.height();
            let leaf = tx.get_leaf(LeafId::Number(height as usize)).await.unwrap();
            assert_eq!(leaf.hash(), block.leaf.hash());
            if is_stripped(height) {
                assert_eq!(leaf, block.leaf.clone().into_digest_form());
            } else {
                assert_eq!(leaf.leaf(), block.leaf.leaf());
            }

            let kept = !is_stripped(height) || height.is_multiple_of(EPOCH_HEIGHT);
            let cert2 = tx.load_cert2(height).await.unwrap();
            assert_eq!(cert2, chain.cert2(block).filter(|_| kept));
        }
        drop(tx);
        for (height, source) in signature_rows(storage, 0).await {
            let boundary_cert2 = source == "cert2" && height % EPOCH_HEIGHT as i64 == 0;
            assert!(
                !is_stripped(height as u64) || boundary_cert2,
                "{height} {source}"
            );
        }
    }

    async fn stripped_height(storage: &SqlStorage) -> Option<u64> {
        let mut tx = storage.read().await.unwrap();
        let stripped = tx.load_stripped_height().await.unwrap()?;
        assert_eq!(stripped.epoch_height, EPOCH_HEIGHT);
        Some(stripped.height)
    }

    /// The height and source of each row of signatures at or above `from`.
    async fn signature_rows(storage: &SqlStorage, from: u64) -> Vec<(i64, String)> {
        let mut tx = storage.read().await.unwrap();
        query_as(
            "SELECT height, source FROM certificate_signatures WHERE height >= $1
             ORDER BY height, source",
        )
        .bind(from as i64)
        .fetch_all(tx.as_mut())
        .await
        .unwrap()
    }

    fn gauge(storage: &SqlStorage, name: &str) -> usize {
        let metrics = storage.metrics.get_subgroup(["signature_stripping"]);
        metrics.unwrap().get_gauge(name).unwrap().get()
    }
}
