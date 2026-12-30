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

use anyhow::{Context, bail, ensure};
use committable::Committable;
use hotshot_metrics::{Gauge, Metrics};
use hotshot_types::{
    data::{EpochNumber, digest_form::HasDigestForm, strip::StripSignatures},
    slh_dsa::{ConsensusParameterSet, ParameterSet},
    traits::{block_contents::BlockHeader, node_implementation::NodeType, signature_key::SchemeId},
    utils::epoch_from_block_number,
};
use tokio::time::sleep;
use versions::SLH_DSA_VERSION;

use super::{
    SqlStorage,
    queries::signatures::CertificateSource,
    transaction::{Prune, Transaction, TransactionMode, Write, query, query_as},
    with_retries,
};
use crate::{
    Header, Payload,
    availability::{Certificate2, LeafQueryData, QueryableHeader, QueryablePayload},
    data_source::{
        VersionedDataSource,
        storage::{
            AvailabilityStorage, UpdateAvailabilityStorage,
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

/// An epoch that keeps its signatures, as nothing stored would prove its leaves without them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnprovenEpoch {
    /// The height of the last block of the epoch.
    pub height: u64,
    pub reason: UnprovenReason,
}

/// What is wrong with the leaf and the cert2 of the last block of an epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnprovenReason {
    /// The leaf is not stored.
    MissingLeaf,
    /// The cert2 is not stored, or its signatures are not.
    MissingCert2,
    /// The stored cert2 does not certify the stored leaf, or the stored signatures are not the
    /// ones it had. The text says which. One of the rows is corrupted or forged.
    MismatchedCert2(String),
}

#[derive(Clone, Debug)]
pub(super) struct StripMetrics {
    height: Box<dyn Gauge>,
    missing_leaf_height: Box<dyn Gauge>,
    missing_cert2_height: Box<dyn Gauge>,
    mismatched_cert2_height: Box<dyn Gauge>,
}

impl StripMetrics {
    pub(super) fn new(metrics: &(impl Metrics + ?Sized)) -> Self {
        Self {
            height: metrics.create_gauge("height".into(), None),
            missing_leaf_height: metrics.create_gauge("missing_leaf_height".into(), None),
            missing_cert2_height: metrics.create_gauge("missing_cert2_height".into(), None),
            mismatched_cert2_height: metrics.create_gauge("mismatched_cert2_height".into(), None),
        }
    }

    /// Sets the gauge of the reason why `epoch` keeps its signatures, and the other ones to 0.
    fn set_unproven(&self, epoch: Option<&UnprovenEpoch>) {
        let (mut missing_leaf, mut missing_cert2, mut mismatched_cert2) = (0, 0, 0);
        if let Some(UnprovenEpoch { height, reason }) = epoch {
            *match reason {
                UnprovenReason::MissingLeaf => &mut missing_leaf,
                UnprovenReason::MissingCert2 => &mut missing_cert2,
                UnprovenReason::MismatchedCert2(_) => &mut mismatched_cert2,
            } = *height as usize;
        }
        self.missing_leaf_height.set(missing_leaf);
        self.missing_cert2_height.set(missing_cert2);
        self.mismatched_cert2_height.set(mismatched_cert2);
    }
}

impl SqlStorage {
    /// Delete the signatures of the SLH-DSA certificates in every epoch older than `cfg` retains.
    ///
    /// The leaves there stay in digest form, with the same hashes. The cert2s are deleted, except
    /// the cert2 of the last block of each epoch: it stays whole and proves the epoch. Certificates
    /// with BLS signatures stay as they are.
    ///
    /// An epoch without a whole cert2 for the stored leaf of its last block is not touched, nor is
    /// any later one, and that epoch is returned.
    ///
    /// Each batch is one transaction that also moves the stripped height, so a run that is
    /// interrupted resumes where it stopped.
    ///
    /// On Postgres a write that began before a batch does not see the new stripped height, and can
    /// commit signatures below it after the batch. Each run first deletes the ones that such writes
    /// left. Until then they are only extra data, as they come with their certificates.
    pub async fn strip_signatures<Types>(
        &self,
        cfg: &StripCfg,
    ) -> anyhow::Result<Option<UnprovenEpoch>>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        let unproven = self.strip_epochs::<Types>(cfg).await?;
        self.strip_metrics.set_unproven(unproven.as_ref());
        Ok(unproven)
    }

    /// Store `cert2`, which a peer sent, as the one that proves the epoch that ends at `height`.
    ///
    /// It replaces a stored one that does not prove the epoch, with its signatures. It has to be
    /// whole and to certify the stored leaf, else this is an error and nothing changes.
    pub async fn store_epoch_end_cert2<Types>(
        &self,
        cfg: &StripCfg,
        height: u64,
        cert2: Certificate2<Types>,
    ) -> anyhow::Result<()>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        let mut tx = self.read().await?;
        let leaf = tx
            .leaf_row::<Types>(height)
            .await?
            .context("the leaf is not stored")?;
        drop(tx);
        let epoch = epoch_from_block_number(height, cfg.epoch_height);
        if let Some(mismatch) = mismatch(&leaf, &cert2, epoch) {
            bail!("the cert2 does not match the stored leaf: {mismatch}");
        }
        ensure!(
            cert2.signatures.is_some() && !cert2.has_digest_form(),
            "the cert2 has no signatures"
        );
        with_retries(
            "storing the cert2 of the last block of an epoch",
            || async {
                let mut tx = self.write().await?;
                tx.delete_cert2_signatures(height).await?;
                tx.insert_cert2(height, cert2.clone()).await?;
                tx.commit().await
            },
        )
        .await
    }

    async fn strip_epochs<Types>(&self, cfg: &StripCfg) -> anyhow::Result<Option<UnprovenEpoch>>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        ensure!(cfg.epoch_height > 0, "stripping signatures needs epochs");
        let stripped = self.load_stripped_height(cfg.epoch_height).await?;
        if let Some(stripped) = stripped {
            self.strip_leftovers(stripped).await?;
        }
        let Some((mut from, newest)) = self
            .heights_to_strip::<Types>(stripped, cfg.epoch_height)
            .await?
        else {
            return Ok(None);
        };
        let mut first_height = stripped.map(|stripped| stripped.first_height);
        loop {
            let epoch = epoch_from_block_number(from, cfg.epoch_height);
            if epoch > cfg.last_stripped_epoch(newest) {
                return Ok(None);
            }
            let last = epoch * cfg.epoch_height;
            let mut tx = self.read().await?;
            let scheme = match tx.check_epoch_end::<Types>(last, epoch).await? {
                Ok(scheme) => scheme,
                Err(reason) => {
                    return Ok(Some(UnprovenEpoch {
                        height: last,
                        reason,
                    }));
                },
            };
            drop(tx);
            // The first 0.8 epochs still have BLS certificates. None of them is deleted, so these
            // epochs do not count as stripped.
            if scheme == SchemeId::Bls && first_height.is_none() {
                from = last + 1;
                continue;
            }
            let first_height = *first_height.get_or_insert(last + 1 - cfg.epoch_height);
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

    /// The height to start from and the height of the newest block, or `None` if there are no
    /// signatures.
    async fn heights_to_strip<Types>(
        &self,
        stripped: Option<StrippedHeight>,
        epoch_height: u64,
    ) -> anyhow::Result<Option<(u64, u64)>>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        let mut tx = self.read().await?;
        let pruned = tx.load_pruned_height().await?;
        let Some(stripped) = stripped else {
            let oldest = pruned.map_or(1, |height| height + 1);
            let Some((signed, newest)) = tx.signed_heights(oldest).await? else {
                return Ok(None);
            };
            let from = tx
                .first_height_to_check::<Types>(oldest, signed, epoch_height)
                .await?;
            return Ok(Some((from, newest)));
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

/// What `cert2` says that is not true of `leaf`, the last block of `epoch`, or `None` if it
/// certifies that leaf. This does not look at the signatures.
fn mismatch<Types>(
    leaf: &LeafQueryData<Types>,
    cert2: &Certificate2<Types>,
    epoch: u64,
) -> Option<String>
where
    Types: NodeType,
{
    let height = leaf.header().block_number();
    let leaf_commit = leaf.leaf().commit();
    if cert2.data.leaf_commit != leaf_commit {
        return Some(format!(
            "it certifies leaf {}, but the stored leaf is {leaf_commit}",
            cert2.data.leaf_commit
        ));
    }
    if cert2.data.block_number != height || cert2.data.epoch != EpochNumber::new(epoch) {
        return Some(format!(
            "it is for block {} in epoch {}, but the leaf is block {height} in epoch {epoch}",
            cert2.data.block_number, cert2.data.epoch
        ));
    }
    None
}

impl Transaction<Write> {
    /// Delete the signatures of the cert2 at `height`, to store it anew. An insert would keep a
    /// corrupted row, as the row is named by the digest of what it should hold.
    async fn delete_cert2_signatures(&mut self, height: u64) -> anyhow::Result<()> {
        query("DELETE FROM certificate_signatures WHERE height = $1 AND source = 'cert2'")
            .bind(height as i64)
            .execute(self.as_mut())
            .await
            .with_context(|| format!("deleting the cert2 signatures at height {height}"))?;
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

    /// Where the first run starts, if `signed` is the lowest height with signatures.
    ///
    /// A node can lack the signatures or the leaves of older SLH-DSA epochs, and store them later.
    /// They are below the stripped height from then on, so the last block of each such epoch has to
    /// be checked as well. This goes down to the first epoch after a BLS one, to the `oldest`
    /// height that is not pruned, or to an epoch whose last leaf is missing, where the run stops.
    async fn first_height_to_check<Types>(
        &mut self,
        oldest: u64,
        signed: u64,
        epoch_height: u64,
    ) -> anyhow::Result<u64>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        let mut from = signed;
        loop {
            let previous_last = (epoch_from_block_number(from, epoch_height) - 1) * epoch_height;
            if previous_last < oldest {
                return Ok(from);
            }
            let leaf = self.leaf_row::<Types>(previous_last).await?;
            if leaf
                .as_ref()
                .is_some_and(|leaf| leaf.header().version() < SLH_DSA_VERSION)
            {
                return Ok(from);
            }
            from = max(oldest, previous_last + 1 - epoch_height);
            if leaf.is_none() {
                return Ok(from);
            }
        }
    }

    /// The scheme of the stored cert2 at `height`, the last block of `epoch`, or why it does not
    /// prove the stored leaf there.
    ///
    /// The view of the cert2 may be later than the one of the leaf, as the last block of an epoch
    /// can be voted on again. The signatures are compared with their digest in the cert2, and not
    /// verified, as there is no stake table here.
    async fn check_epoch_end<Types>(
        &mut self,
        height: u64,
        epoch: u64,
    ) -> anyhow::Result<Result<SchemeId, UnprovenReason>>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        let Some(leaf) = self.leaf_row::<Types>(height).await? else {
            return Ok(Err(UnprovenReason::MissingLeaf));
        };
        let Some(cert2) = self.load_cert2_row::<Types>(height).await? else {
            return Ok(Err(UnprovenReason::MissingCert2));
        };
        if let Some(mismatch) = mismatch(&leaf, &cert2, epoch) {
            return Ok(Err(UnprovenReason::MismatchedCert2(mismatch)));
        }
        let scheme = if cert2.has_digest_form() {
            SchemeId::SlhDsa
        } else {
            SchemeId::Bls
        };
        let signatures = self
            .load_signatures(height, CertificateSource::Cert2)
            .await?;
        Ok(match cert2.restore_signatures(&signatures) {
            Err(err) => Err(UnprovenReason::MismatchedCert2(format!(
                "the stored signatures are not the ones it had: {err}"
            ))),
            Ok(cert2) if cert2.signatures.is_none() || cert2.has_digest_form() => {
                Err(UnprovenReason::MissingCert2)
            },
            Ok(_) => Ok(scheme),
        })
    }

    /// The leaf at `height` in digest form, which has the same commitment.
    async fn leaf_row<Types>(&mut self, height: u64) -> anyhow::Result<Option<LeafQueryData<Types>>>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
        Payload<Types>: QueryablePayload<Types>,
    {
        let height = height as usize;
        let mut leaves = self.get_leaf_range(height..=height).await?;
        Ok(leaves.pop().transpose()?)
    }
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;
    use tokio::{spawn, time::timeout};

    use super::{
        super::{Backend as _, Db, DbKind, testing::TmpDb},
        *,
    };
    use crate::{
        availability::LeafId,
        data_source::storage::{
            NodeStorage, StorageConnectionType,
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
            assert_eq!(strip(&storage, retained).await, None);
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

            assert_eq!(strip(&storage, 0).await, None);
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

        let missing = unproven(10, UnprovenReason::MissingCert2);
        assert_eq!(strip(&storage, 0).await, Some(missing.clone()));
        assert_eq!(gauge(&storage, "missing_cert2_height"), 10);

        // One in digest form does not prove the epoch either.
        let boundary = chain.cert2(&chain.blocks()[10]).unwrap();
        store_cert2(&storage, 10, boundary.strip_signatures().0).await;
        assert_eq!(strip(&storage, 0).await, Some(missing));
        assert_eq!(stripped_height(&storage).await, Some(5));
        assert_eq!(signature_rows(&storage, 6).await, before);

        store_cert2s(&storage, &chain, [10]).await;
        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(gauge(&storage, "missing_cert2_height"), 0);
        assert_stripped_to(&storage, &chain, Some(15)).await;
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_a_missing_boundary_leaf_stops_the_run() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, &chain.blocks()[..10]).await;
        store_leaves(&storage, &chain.blocks()[11..]).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        let before = signature_rows(&storage, 6).await;

        let missing = unproven(10, UnprovenReason::MissingLeaf);
        assert_eq!(strip(&storage, 0).await, Some(missing));
        assert_eq!(gauge(&storage, "missing_leaf_height"), 10);
        assert_eq!(gauge(&storage, "missing_cert2_height"), 0);
        assert_eq!(stripped_height(&storage).await, Some(5));
        assert_eq!(signature_rows(&storage, 6).await, before);

        store_leaves(&storage, &chain.blocks()[10..=10]).await;
        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(gauge(&storage, "missing_leaf_height"), 0);
        assert_stripped_to(&storage, &chain, Some(15)).await;
    }

    /// A cert2 that does not certify the stored leaf stays until there is one that does.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_a_mismatched_boundary_cert2_stops_the_run() {
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let whole = chain.cert2(&chain.blocks()[10]).unwrap();
        let other = chain.cert2(&chain.blocks()[9]).unwrap();
        let edit = |edit: fn(&mut Certificate2<MockTypes>, Certificate2<MockTypes>)| {
            let mut cert2 = whole.clone();
            edit(&mut cert2, other.clone());
            cert2
        };
        let cases = [
            (
                edit(|cert2, other| cert2.data.leaf_commit = other.data.leaf_commit),
                "it certifies leaf",
            ),
            (
                edit(|cert2, _| cert2.data.block_number = 15),
                "it is for block 15",
            ),
            (
                edit(|cert2, _| cert2.data.epoch = EpochNumber::new(3)),
                "it is for block 10 in epoch 3",
            ),
        ];
        for (cert2, expected) in cases {
            let db = TmpDb::init().await;
            let storage = storage_with(&db, chain.blocks()).await;
            store_cert2s(&storage, &chain, (1..=TIP).filter(|height| *height != 10)).await;
            store_cert2(&storage, 10, cert2.clone()).await;
            let before = signature_rows(&storage, 6).await;

            assert_mismatched(strip(&storage, 0).await, expected);
            assert_eq!(gauge(&storage, "mismatched_cert2_height"), 10);
            assert_eq!(gauge(&storage, "missing_cert2_height"), 0);
            assert_eq!(stripped_height(&storage).await, Some(5));
            assert_eq!(signature_rows(&storage, 6).await, before);

            // A peer's cert2 for another leaf, or without signatures, does not take its place.
            for refused in [cert2.clone(), whole.clone().strip_signatures().0] {
                store_epoch_end(&storage, refused).await.unwrap_err();
            }
            let stored = storage.read().await.unwrap().load_cert2(10).await.unwrap();
            assert_eq!(stored, Some(cert2));

            store_epoch_end(&storage, whole.clone()).await.unwrap();
            assert_eq!(strip(&storage, 0).await, None);
            assert_eq!(gauge(&storage, "mismatched_cert2_height"), 0);
            assert_stripped_to(&storage, &chain, Some(15)).await;
        }
    }

    /// The signatures of another cert2, which are as long as the right ones, do not pass for them.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_other_signatures_than_the_boundary_cert2_had_stop_the_run() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        let (_, other) = chain.cert2(&chain.blocks()[9]).unwrap().strip_signatures();
        let mut tx = storage.write().await.unwrap();
        query(
            "UPDATE certificate_signatures SET signatures = $1
             WHERE height = 10 AND source = 'cert2'",
        )
        .bind(other.into_values().next().unwrap())
        .execute(tx.as_mut())
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let before = signature_rows(&storage, 6).await;

        let expected = "the stored signatures are not the ones it had";
        assert_mismatched(strip(&storage, 0).await, expected);
        assert_eq!(gauge(&storage, "mismatched_cert2_height"), 10);
        assert_eq!(stripped_height(&storage).await, Some(5));
        assert_eq!(signature_rows(&storage, 6).await, before);

        let whole = chain.cert2(&chain.blocks()[10]).unwrap();
        store_epoch_end(&storage, whole).await.unwrap();
        assert_eq!(strip(&storage, 0).await, None);
        assert_stripped_to(&storage, &chain, Some(15)).await;
    }

    /// The last block of an epoch can be voted on again, at a view after its own.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_a_boundary_cert2_of_a_later_view_is_accepted() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        let mut cert2 = chain.cert2(&chain.blocks()[10]).unwrap();
        cert2.view_number += 3;
        store_cert2(&storage, 10, cert2.clone()).await;

        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(stripped_height(&storage).await, Some(15));
        let stored = storage.read().await.unwrap().load_cert2(10).await.unwrap();
        assert_eq!(stored, Some(cert2));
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
        assert_eq!(strip(&storage, 1).await, None);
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
        assert_eq!(strip(&storage, 2).await, None);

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
            async move { strip(&storage, 1).await }
        });
        wait_for_blocked_delete(&storage).await;
        write.commit().await.unwrap();
        lock.revert().await;
        assert_eq!(run.await.unwrap(), None);

        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_earliest_cert2(6).await.unwrap(), Some(cert2));
        drop(tx);
        assert_eq!(strip(&storage, 1).await, None);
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
        assert_eq!(strip(&storage, 0).await, None);
        write.commit().await.unwrap();
        assert!(
            signature_rows(&storage, 7)
                .await
                .iter()
                .any(|row| row.0 == 7)
        );

        assert_eq!(strip(&storage, 0).await, None);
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
        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(stripped_height(&storage).await, None);

        store_leaves(&storage, &slh_dsa.blocks()[6..]).await;
        store_cert2s(&storage, &slh_dsa, 6..=TIP).await;
        // The first cert2 of the epoch has BLS signatures as well.
        store_cert2s(&storage, &bls, [6]).await;
        assert_eq!(strip(&storage, 1).await, None);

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

    /// On a node that still fetches old blocks, the first run also checks the epochs before the first
    /// signatures, as they are below the stripped height after it.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_the_first_run_checks_older_epochs() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let blocks = chain.blocks();
        let storage = storage_with(&db, &blocks[11..]).await;
        store_cert2s(&storage, &chain, 11..=TIP).await;

        for heights in [6..=10, 1..=5] {
            let missing = unproven(*heights.end() as u64, UnprovenReason::MissingLeaf);
            assert_eq!(strip(&storage, 0).await, Some(missing));
            // Blocks fetched as a range come without signatures.
            let mut fetched = blocks[heights].to_vec();
            for block in &mut fetched {
                block.leaf = block.leaf.clone().into_digest_form();
            }
            store_leaves(&storage, &fetched).await;
        }
        for height in [5, 10] {
            let missing = unproven(height, UnprovenReason::MissingCert2);
            assert_eq!(strip(&storage, 0).await, Some(missing));
            store_cert2s(&storage, &chain, [height]).await;
        }
        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(stripped_height(&storage).await, Some(15));
    }

    /// After the upgrade to 0.8 the first epochs still sign with BLS. Their cert2s stay and do not
    /// count as stripped, so that a missing one is still fetched.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_the_first_epochs_after_the_upgrade_are_not_stripped() {
        let db = TmpDb::init().await;
        let bls = chain_to(5, SchemeId::Bls).await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let mut blocks = chain.blocks().to_vec();
        for block in &mut blocks[..=5] {
            // As good as a leaf with BLS certificates: there are no signatures beside it.
            block.leaf = block.leaf.clone().into_digest_form();
        }
        let storage = storage_with(&db, &blocks).await;
        let bls_cert2 = |height: usize| {
            let mut cert2 = chain.cert2(&chain.blocks()[height]).unwrap();
            cert2.signatures = bls.cert2(&bls.blocks()[height]).unwrap().signatures;
            cert2
        };
        for height in 1..=5 {
            store_cert2(&storage, height as u64, bls_cert2(height)).await;
        }
        store_cert2s(&storage, &chain, 6..=TIP).await;

        // Only the BLS epoch is old enough.
        assert_eq!(strip(&storage, 2).await, None);
        assert_eq!(stripped_height(&storage).await, None);

        assert_eq!(strip(&storage, 0).await, None);
        let mut tx = storage.read().await.unwrap();
        let stripped = tx.load_stripped_height().await.unwrap().unwrap();
        assert_eq!((stripped.first_height, stripped.height), (6, 15));
        for height in 1..=5 {
            let cert2 = tx.load_cert2(height as u64).await.unwrap();
            assert_eq!(cert2, Some(bls_cert2(height)));
            assert!(!stripped.is_cert2_stripped(height as u64));
        }
        let cert2: Option<Certificate2<MockTypes>> = tx.load_cert2(6).await.unwrap();
        assert_eq!(cert2, None);
        assert!(stripped.is_cert2_stripped(6));
    }

    /// Epochs with BLS signatures are not checked, so their blocks may be missing.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_the_first_run_does_not_check_bls_epochs() {
        let db = TmpDb::init().await;
        let bls = chain_to(5, SchemeId::Bls).await;
        let slh_dsa = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, &bls.blocks()[5..]).await;
        store_leaves(&storage, &slh_dsa.blocks()[6..]).await;
        store_cert2s(&storage, &slh_dsa, 6..=TIP).await;

        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(stripped_height(&storage).await, Some(15));
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_the_first_run_does_not_check_pruned_epochs() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let mut storage = storage_with(&db, chain.blocks()).await;
        storage.set_pruning_config(Default::default());
        store_cert2s(&storage, &chain, 1..=TIP).await;
        storage
            .prune_data_batch(&PrunerCfg::default(), 7)
            .await
            .unwrap();

        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(stripped_height(&storage).await, Some(15));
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

        assert_eq!(strip(&storage, 2).await, None);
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

        assert_eq!(strip(&storage, 0).await, None);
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
        assert_eq!(strip(&storage, 0).await, None);
        assert_eq!(stripped_height(&storage).await, Some(15));
    }

    /// The kept cert2s are the ones that end an epoch of the length that was used so far.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_another_epoch_height_is_an_error() {
        let db = TmpDb::init().await;
        let chain = chain_to(TIP, SchemeId::SlhDsa).await;
        let storage = storage_with(&db, chain.blocks()).await;
        store_cert2s(&storage, &chain, 1..=TIP).await;
        assert_eq!(strip(&storage, 1).await, None);

        let cfg = StripCfg {
            epoch_height: 4,
            retained_epochs: 0,
        };
        let res = storage.strip_signatures::<MockTypes>(&cfg).await;
        res.unwrap_err();
        assert_stripped_to(&storage, &chain, Some(10)).await;
    }

    async fn strip(storage: &SqlStorage, retained_epochs: u64) -> Option<UnprovenEpoch> {
        let cfg = retaining(retained_epochs);
        storage.strip_signatures::<MockTypes>(&cfg).await.unwrap()
    }

    async fn store_epoch_end(
        storage: &SqlStorage,
        cert2: Certificate2<MockTypes>,
    ) -> anyhow::Result<()> {
        storage
            .store_epoch_end_cert2(&retaining(0), 10, cert2)
            .await
    }

    fn unproven(height: u64, reason: UnprovenReason) -> UnprovenEpoch {
        UnprovenEpoch { height, reason }
    }

    /// Asserts that the cert2 at height 10 is the mismatched one, and why.
    fn assert_mismatched(epoch: Option<UnprovenEpoch>, expected: &str) {
        let Some(UnprovenEpoch {
            height: 10,
            reason: UnprovenReason::MismatchedCert2(mismatch),
        }) = epoch
        else {
            panic!("not mismatched at height 10: {epoch:?}");
        };
        assert!(mismatch.contains(expected), "{mismatch}");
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
