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

use std::{fmt::Debug, time::Duration};

use anyhow::bail;
use async_trait::async_trait;
use hotshot_types::utils::is_last_block;

/// How far a node has deleted the signatures of its SLH-DSA certificates.
///
/// Leaves at or below the height are in digest form. The cert2s from the first height up to there
/// are deleted, except the cert2 of the last block of each epoch, which proves the whole epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StrippedHeight {
    /// The first block of the first epoch that was stripped. The cert2s below it have BLS
    /// signatures, which are never deleted, so one that is missing there may be fetched.
    pub first_height: u64,
    pub height: u64,
    /// The number of blocks in an epoch.
    pub epoch_height: u64,
}

impl StrippedHeight {
    /// Whether the signatures of a leaf at `height` are deleted.
    pub fn is_leaf_stripped(&self, height: u64) -> bool {
        height <= self.height
    }

    /// Whether a cert2 for `height` is deleted.
    pub fn is_cert2_stripped(&self, height: u64) -> bool {
        (self.first_height..=self.height).contains(&height)
            && !is_last_block(height, self.epoch_height)
    }
}

#[derive(Clone, Debug)]
pub struct PrunerCfg {
    pruning_threshold: Option<u64>,
    minimum_retention: Duration,
    target_retention: Duration,
    state_minimum_retention: Duration,
    state_target_retention: Duration,
    batch_size: u64,
    batch_bytes: u64,
    max_usage: u16,
    interval: Duration,
    incremental_vacuum_pages: u64,
    state_tables: Vec<String>,
}

#[async_trait]
pub trait PruneStorage: PrunerConfig {
    type Pruner<'a>: Default + Send
    where
        Self: 'a;

    async fn prune<'a>(&'a self, _pruner: &mut Self::Pruner<'a>) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    /// Called with the height of each decided block, before the block is stored.
    ///
    /// On a fresh pruned database, the first block above genesis marks the blocks below it as
    /// pruned, without deleting anything. A pruned node only keeps recent blocks, and otherwise the
    /// proactive scan and the fetches of missing parents would download the whole history, only for
    /// the pruner to delete it.
    async fn init_pruned_height(&self, _height: u64) -> anyhow::Result<()> {
        Ok(())
    }

    /// Delete the transaction and payload totals and give their space back, and return whether
    /// there were any.
    ///
    /// A data source without an aggregator calls this at startup: it never reads or adds to the
    /// totals, so the ones an earlier run left only take space.
    async fn delete_leftover_aggregates(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
}

#[async_trait]
pub trait PrunedHeightStorage: Sized {
    async fn load_pruned_height(&mut self) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    async fn load_state_pruned_height(&mut self) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    /// How far signatures are deleted, or `None` if this storage never deleted any.
    async fn load_stripped_height(&mut self) -> anyhow::Result<Option<StrippedHeight>> {
        Ok(None)
    }
}

#[async_trait]
pub trait PrunedHeightDataSource: Sized {
    async fn load_pruned_height(&self) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    async fn load_state_pruned_height(&self) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    /// How far signatures are deleted, or `None` if this node never deleted any.
    async fn load_stripped_height(&self) -> anyhow::Result<Option<StrippedHeight>> {
        Ok(None)
    }
}

pub trait PrunerConfig {
    fn set_pruning_config(&mut self, _cfg: PrunerCfg) {}
    fn get_pruning_config(&self) -> Option<PrunerCfg> {
        None
    }
}

impl PrunerCfg {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(pruning_threshold) = self.pruning_threshold
            && pruning_threshold == 0
        {
            bail!("pruning_threshold must be greater than 0 or set to None")
        }

        if self.max_usage > 10000 {
            bail!("max_usage must be less than or equal to 10000")
        }

        if self.batch_size == 0 {
            bail!("batch_size must be greater than 0")
        }

        Ok(())
    }

    pub fn with_state_tables(mut self, state_tables: Vec<String>) -> Self {
        self.state_tables = state_tables;
        self
    }

    pub fn with_pruning_threshold(mut self, pruning_threshold: u64) -> Self {
        self.pruning_threshold = Some(pruning_threshold);
        self
    }

    pub fn with_minimum_retention(mut self, minimum_retention: Duration) -> Self {
        self.minimum_retention = minimum_retention;
        self
    }

    pub fn with_state_minimum_retention(mut self, state_minimum_retention: Duration) -> Self {
        self.state_minimum_retention = state_minimum_retention;
        self
    }

    pub fn with_target_retention(mut self, target_retention: Duration) -> Self {
        self.target_retention = target_retention;
        self
    }

    pub fn with_state_target_retention(mut self, state_target_retention: Duration) -> Self {
        self.state_target_retention = state_target_retention;
        self
    }

    pub fn with_batch_size(mut self, batch_size: u64) -> Self {
        self.batch_size = batch_size;
        self
    }

    pub fn with_batch_bytes(mut self, batch_bytes: u64) -> Self {
        self.batch_bytes = batch_bytes;
        self
    }

    pub fn with_max_usage(mut self, max_usage: u16) -> Self {
        self.max_usage = max_usage;
        self
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    pub fn with_incremental_vacuum_pages(mut self, pages: u64) -> Self {
        self.incremental_vacuum_pages = pages;
        self
    }

    /// Disk space threshold (in bytes).
    ///
    /// If the disk usage exceeds this threshold, pruning of data starts from
    /// the oldest data and continues until the disk usage falls below `MAX_USAGE
    /// or until the oldest data is younger than `MINIMUM_RETENTION`
    pub fn pruning_threshold(&self) -> Option<u64> {
        self.pruning_threshold
    }

    /// Minimum data retention period
    ///
    /// Data younger than this is never pruned, regardless of disk usage.
    pub fn minimum_retention(&self) -> Duration {
        self.minimum_retention
    }

    /// Target data retention period
    ///
    /// This is the ideal period for which data should be retained
    /// data younger than this and older than `MINIMUM_RETENTION` may be pruned if disk usage exceeds the `pruning_threshold`.
    pub fn target_retention(&self) -> Duration {
        self.target_retention
    }

    /// Minimum state retention period
    ///
    /// State younger than this is never pruned, regardless of disk usage.
    pub fn state_minimum_retention(&self) -> Duration {
        self.state_minimum_retention
    }

    /// Target state retention period
    ///
    /// This is the ideal period for which state should be retained
    /// state younger than this and older than `STATE_MINIMUM_RETENTION` may be pruned if disk usage exceeds the `pruning_threshold`.
    ///
    /// Whatever the retention, state is never pruned to or past the newest merklized state
    /// height, which the state writer resumes from.
    pub fn state_target_retention(&self) -> Duration {
        self.state_target_retention
    }

    /// Number of blocks to remove in a single pruning operation.
    pub fn batch_size(&self) -> u64 {
        self.batch_size
    }

    /// Most bytes of certificates and payloads to remove in a single pruning operation.
    ///
    /// This applies together with [`batch_size`](Self::batch_size). A batch always holds at least
    /// one block.
    pub fn batch_bytes(&self) -> u64 {
        self.batch_bytes
    }

    /// Maximum disk usage (in basis points).
    ///
    /// Pruning stops once the disk usage falls below this value, even if
    /// some data older than the `MINIMUM_RETENTION` remains. Values range
    /// from 0 (0%) to 10000 (100%).
    pub fn max_usage(&self) -> u16 {
        self.max_usage
    }

    /// Pruning interval
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// pages to remove from freelist during SQLite vacuuming
    pub fn incremental_vacuum_pages(&self) -> u64 {
        self.incremental_vacuum_pages
    }

    /// State tables to prune
    pub fn state_tables(&self) -> &[String] {
        &self.state_tables
    }
}

impl Default for PrunerCfg {
    fn default() -> Self {
        Self {
            // 3 TB
            pruning_threshold: Some(3 * 10_u64.pow(12)),
            // 1 day
            minimum_retention: Duration::from_secs(24 * 3600),
            // 7 days
            target_retention: Duration::from_secs(7 * 24 * 3600),
            // 1 day
            state_minimum_retention: Duration::from_secs(24 * 3600),
            // 7 days
            state_target_retention: Duration::from_secs(7 * 24 * 3600),
            batch_size: 100,
            // 100 MB
            batch_bytes: 100_000_000,
            // 80%
            max_usage: 8000,
            // 1.5 hour
            interval: Duration::from_secs(5400),
            // 8000 pages
            incremental_vacuum_pages: 8000,
            state_tables: Vec::new(),
        }
    }
}
