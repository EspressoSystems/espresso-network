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

#![cfg(feature = "sql-data-source")]
use std::{
    cmp::min,
    fmt::Debug,
    future::Future,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use async_trait::async_trait;
use backon::{BackoffBuilder, ExponentialBuilder};
use chrono::Utc;
use hotshot_metrics::{Gauge, Metrics, prometheus::PrometheusMetrics};
use hotshot_types::{data::VidShare, traits::node_implementation::NodeType};
use itertools::Itertools;
use log::LevelFilter;
use sqlx::{
    ConnectOptions, Row,
    pool::{Pool, PoolOptions},
};
use tokio::time::sleep;
use tracing::instrument;

use crate::{
    Header, QueryError, QueryResult,
    availability::{QueryableHeader, QueryablePayload, VidCommonMetadata, VidCommonQueryData},
    data_source::{
        VersionedDataSource,
        storage::{
            MerklizedStateHeightStorage, SerializableRetry,
            pruning::{PruneStorage, PrunedHeightStorage, PrunerCfg, PrunerConfig},
        },
        update::Transaction as _,
    },
    node::BlockId,
    status::HasMetrics,
};
pub extern crate sqlx;
pub use sqlx::{Database, Sqlite};

// Loaded through `#[path]` by each backend module, so its children are named from here.
#[path = "sql/data_source.rs"]
pub mod data_source;
#[path = "sql/db.rs"]
mod db;
#[path = "sql/migrate.rs"]
mod migrate;
#[path = "sql/migration.rs"]
pub mod migration;
#[path = "sql/queries.rs"]
pub(in crate::data_source::storage::sql) mod queries;
#[path = "sql/strip.rs"]
mod strip;
#[path = "sql/transaction.rs"]
mod transaction;

pub use anyhow::Error;
pub use data_source::{Builder, SqlDataSource};
pub use db::*;
pub use include_dir::include_dir;
pub use queries::QueryBuilder;
pub use refinery::Migration;
pub use strip::{StripCfg, UnprovenEpoch, UnprovenReason};
pub use transaction::*;

use self::{migrate::Migrator, strip::StripMetrics, transaction::PoolMetrics};
pub use super::super::retry::SerializableRetryConfig;
use super::{super::retry::is_serialization_conflict_err, Db};
use crate::data_source::storage::{AvailabilityStorage, NodeStorage, sql::StorageConnectionType};

/// The migrations required to build the default schema for this version of [`SqlStorage`].
pub fn default_migrations() -> Vec<Migration> {
    let mut migrations = Db::migrations();

    // Check version uniqueness and sort by version.
    validate_migrations(&mut migrations).expect("default migrations are invalid");

    // Check that all migration versions are multiples of 100, so that custom migrations can be
    // inserted in between.
    for m in &migrations {
        if m.version() <= 30 {
            // An older version of this software used intervals of 10 instead of 100. This was
            // changed to allow more custom migrations between each default migration, but we must
            // still accept older migrations that followed the older rule.
            assert!(
                m.version() > 0 && m.version() % 10 == 0,
                "legacy default migration version {} is not a positive multiple of 10",
                m.version()
            );
        } else {
            assert!(
                m.version() % 100 == 0,
                "default migration version {} is not a multiple of 100",
                m.version()
            );
        }
    }

    migrations
}

/// Validate and preprocess a sequence of migrations.
///
/// * Ensure all migrations have distinct versions
/// * Ensure migrations are sorted by increasing version
fn validate_migrations(migrations: &mut [Migration]) -> Result<(), Error> {
    migrations.sort_by_key(|m| m.version());

    // Check version uniqueness.
    for (prev, next) in migrations.iter().zip(migrations.iter().skip(1)) {
        if next <= prev {
            return Err(Error::msg(format!(
                "migration versions are not strictly increasing ({prev}->{next})"
            )));
        }
    }

    Ok(())
}

/// Add custom migrations to a default migration sequence.
///
/// Migrations in `custom` replace migrations in `default` with the same version. Otherwise, the two
/// sequences `default` and `custom` are merged so that the resulting sequence is sorted by
/// ascending version number. Each of `default` and `custom` is assumed to be the output of
/// [`validate_migrations`]; that is, each is sorted by version and contains no duplicate versions.
fn add_custom_migrations(
    default: impl IntoIterator<Item = Migration>,
    custom: impl IntoIterator<Item = Migration>,
) -> impl Iterator<Item = Migration> {
    default
        .into_iter()
        // Merge sorted lists, joining pairs of equal version into `EitherOrBoth::Both`.
        .merge_join_by(custom, |l, r| l.version().cmp(&r.version()))
        // Prefer the custom migration for a given version when both default and custom versions
        // are present.
        .map(|pair| pair.reduce(|_, custom| custom))
}

#[derive(Clone)]
pub struct Config {
    pub(super) db_opt: <Db as Backend>::ConnectOptions,

    pool_opt: PoolOptions<Db>,

    /// Extra pool_opt to allow separately configuring the connection pool for query service.
    /// SQLite shares one pool between both connection types, so it ignores this.
    pool_opt_query: PoolOptions<Db>,

    pub(super) schema: String,
    reset: bool,
    migrations: Vec<Migration>,
    no_migrations: bool,
    pruner_cfg: Option<PrunerCfg>,
    archive: bool,
    serializable_retry_config: SerializableRetryConfig,
    pool: Option<Pool<Db>>,
}

impl Default for Config {
    fn default() -> Self {
        Self::with_connect_options(Db::default_connect_options())
    }
}

impl Config {
    // Each backend implements `From` for its own connect options in its own module. A `From` over
    // the projection `<Db as Backend>::ConnectOptions` would not be normalized by coherence, and
    // would then conflict with every other `From` and `TryFrom` impl for `Config`.
    pub(super) fn with_connect_options(db_opt: <Db as Backend>::ConnectOptions) -> Self {
        Self {
            db_opt,
            pool_opt: PoolOptions::default(),
            pool_opt_query: PoolOptions::default(),
            schema: "hotshot".into(),
            reset: false,
            migrations: vec![],
            no_migrations: false,
            pruner_cfg: None,
            archive: false,
            serializable_retry_config: SerializableRetryConfig::default(),
            pool: None,
        }
    }
}

impl FromStr for Config {
    type Err = sqlx::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::with_connect_options(
            <Db as Backend>::ConnectOptions::from_str(s)?,
        ))
    }
}

impl Config {
    /// Sets the database connection pool
    /// This allows reusing an existing connection pool when building a new `SqlStorage` instance.
    pub fn pool(mut self, pool: Pool<Db>) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Set the retry policy for transactions aborted by PostgreSQL serialization conflicts.
    pub fn serializable_retry(mut self, cfg: SerializableRetryConfig) -> Self {
        self.serializable_retry_config = cfg;
        self
    }

    /// Reset the schema on connection.
    ///
    /// When this [`Config`] is used to [`connect`](Self::connect) a [`SqlDataSource`], if this
    /// option is set, the Postgres schema or the SQLite file will first be dropped and then
    /// recreated, yielding a completely fresh instance of the query service.
    ///
    /// This is a particularly useful capability for development and staging environments. Still, it
    /// must be used with extreme caution, as using this will irrevocably delete any data pertaining
    /// to the query service in the database.
    pub fn reset_schema(mut self) -> Self {
        self.reset = true;
        self
    }

    /// Add custom migrations to run when connecting to the database.
    pub fn migrations(mut self, migrations: impl IntoIterator<Item = Migration>) -> Self {
        self.migrations.extend(migrations);
        self
    }

    /// Skip all migrations when connecting to the database.
    pub fn no_migrations(mut self) -> Self {
        self.no_migrations = true;
        self
    }

    /// Enable pruning with a given configuration.
    ///
    /// If [`archive`](Self::archive) was previously specified, this will override it.
    pub fn pruner_cfg(mut self, cfg: PrunerCfg) -> Result<Self, Error> {
        cfg.validate()?;
        self.pruner_cfg = Some(cfg);
        self.archive = false;
        Ok(self)
    }

    /// Disable pruning and reconstruct previously pruned data.
    ///
    /// While running without pruning is the default behavior, the default will not try to
    /// reconstruct data that was pruned in a previous run where pruning was enabled. This option
    /// instructs the service to run without pruning _and_ reconstruct all previously pruned data by
    /// fetching from peers.
    ///
    /// If [`pruner_cfg`](Self::pruner_cfg) was previously specified, this will override it.
    pub fn archive(mut self) -> Self {
        self.pruner_cfg = None;
        self.archive = true;
        self
    }

    /// Set the maximum idle time of a connection.
    ///
    /// Any connection which has been open and unused longer than this duration will be
    /// automatically closed to reduce load on the server.
    pub fn idle_connection_timeout(mut self, timeout: Duration) -> Self {
        self.pool_opt = self.pool_opt.idle_timeout(Some(timeout));
        self.pool_opt_query = self.pool_opt_query.idle_timeout(Some(timeout));
        self
    }

    /// Set the maximum lifetime of a connection.
    ///
    /// Any connection which has been open longer than this duration will be automatically closed
    /// (and, if needed, replaced), even if it is otherwise healthy. It is good practice to refresh
    /// even healthy connections once in a while (e.g. daily) in case of resource leaks in the
    /// server implementation.
    pub fn connection_timeout(mut self, timeout: Duration) -> Self {
        self.pool_opt = self.pool_opt.max_lifetime(Some(timeout));
        self.pool_opt_query = self.pool_opt_query.max_lifetime(Some(timeout));
        self
    }

    /// Set the minimum number of connections to maintain at any time.
    ///
    /// The data source will, to the best of its ability, maintain at least `min` open connections
    /// at all times. This can be used to reduce the latency hit of opening new connections when at
    /// least this many simultaneous connections are frequently needed.
    pub fn min_connections(mut self, min: u32) -> Self {
        self.pool_opt = self.pool_opt.min_connections(min);
        self
    }

    /// Set the minimum number of connections of the query pool. SQLite has one pool, so this does
    /// nothing there.
    pub fn query_min_connections(mut self, min: u32) -> Self {
        self.pool_opt_query = self.pool_opt_query.min_connections(min);
        self
    }

    /// Set the maximum number of connections to maintain at any time.
    ///
    /// Once `max` connections are in use simultaneously, further attempts to acquire a connection
    /// (or begin a transaction) will block until one of the existing connections is released.
    pub fn max_connections(mut self, max: u32) -> Self {
        self.pool_opt = self.pool_opt.max_connections(max);
        self
    }

    /// Set the maximum number of connections of the query pool. SQLite has one pool, so this does
    /// nothing there.
    pub fn query_max_connections(mut self, max: u32) -> Self {
        self.pool_opt_query = self.pool_opt_query.max_connections(max);
        self
    }

    /// Log at WARN level any time a SQL statement takes longer than `threshold`.
    ///
    /// The default threshold is 1s.
    pub fn slow_statement_threshold(mut self, threshold: Duration) -> Self {
        self.db_opt = self
            .db_opt
            .log_slow_statements(LevelFilter::Warn, threshold);
        self
    }
}

/// Heights of totals [`SqlStorage::delete_aggregates`] deletes per transaction on SQLite, when a
/// data source without an aggregator deletes the ones an earlier run left.
const AGGREGATE_DELETE_HEIGHTS: u64 = 1000;

/// The pause between two transactions of [`SqlStorage::delete_aggregates`].
const AGGREGATE_DELETE_PAUSE: Duration = Duration::from_millis(250);

/// Run `op`, and retry it with backoff when it fails, so that one failed transaction does not end
/// work that takes hours. `what` names it in the warnings.
async fn with_retries<T, F, Fut>(what: &str, mut op: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let mut backoff = ExponentialBuilder::default().with_max_times(10).build();
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) => match backoff.next() {
                Some(delay) => {
                    tracing::warn!("retrying {what}: {err:#}");
                    sleep(delay).await;
                },
                None => return Err(err),
            },
        }
    }
}

/// Storage for the APIs provided in this crate, backed by a remote PostgreSQL database.
#[derive(Clone, Debug)]
pub struct SqlStorage {
    pool: Pool<Db>,
    metrics: PrometheusMetrics,
    pool_metrics: PoolMetrics,
    pruned_heights: PrunedHeightMetrics,
    strip_metrics: StripMetrics,
    pruner_cfg: Option<PrunerCfg>,
    serializable_retry_config: SerializableRetryConfig,
    // Set by the first `init_pruned_height` above genesis. Clones share it.
    pruned_height_initialized: Arc<AtomicBool>,
}

#[derive(Debug)]
struct PruneState {
    min_height: u64,
    target_height: u64,
    minimum_retention_height: u64,
}

/// A data batch deletes at most `CERT2_PRUNE_FACTOR * batch_size` cert2s, the lowest first.
///
/// A node that pruned before cert2s were pruned has a backlog of them below its pruned height.
/// Each batch adds up to `batch_size` more, so the backlog only shrinks with a factor above 1.
const CERT2_PRUNE_FACTOR: u64 = 10;

fn next_batch(from: u64, batch_size: u64, target: u64) -> Option<u64> {
    // A zero step would underflow the subtraction to `u64::MAX` and prune the whole table.
    let step = batch_size.max(1);
    (from < target).then(|| min(from.saturating_add(step), target) - 1)
}

impl PruneState {
    /// The exclusive height bound of the next batch below the target retention, if any remains.
    fn next_target_bound(&self) -> Option<u64> {
        (self.min_height < self.target_height).then_some(self.target_height)
    }

    /// The exclusive height bound of the next batch below the minimum retention, if any remains.
    fn next_extra_bound(&self) -> Option<u64> {
        (self.min_height < self.minimum_retention_height).then_some(self.minimum_retention_height)
    }

    /// The inclusive end of the next batch below `bound`.
    ///
    /// `first_present` is the lowest height at or above the cursor that has any rows. Heights
    /// without rows cost nothing to delete, so a span of them is consumed in one batch instead of
    /// `batch_size` heights at a time. The populated part of the batch is still at most
    /// `batch_size` heights, so widening it over an empty span does not add work per transaction.
    ///
    /// `bound` is at least 1: callers only produce a bound when the cursor is below it.
    fn batch_end(bound: u64, batch_size: u64, first_present: Option<u64>) -> u64 {
        debug_assert!(bound >= 1, "a batch bound is always above the cursor");
        first_present
            .and_then(|height| next_batch(height, batch_size, bound))
            .unwrap_or(bound - 1)
    }
}

#[derive(Debug)]
pub struct Pruner<'a> {
    data: PruneState,
    state: PruneState,
    cfg: &'a PrunerCfg,
    extra_pruning: bool,
}

#[derive(Clone, Copy, Debug)]
enum PruneCategory {
    Data,
    State,
}

#[derive(Clone, Debug)]
struct PrunedHeightMetrics {
    data: Box<dyn Gauge>,
    state: Box<dyn Gauge>,
}

impl PrunedHeightMetrics {
    fn new(metrics: &(impl Metrics + ?Sized)) -> PrunedHeightMetrics {
        PrunedHeightMetrics {
            data: metrics.create_gauge("data_height".into(), None),
            state: metrics.create_gauge("state_height".into(), None),
        }
    }

    fn set(&self, category: PruneCategory, height: u64) {
        match category {
            PruneCategory::Data => self.data.set(height as usize),
            PruneCategory::State => self.state.set(height as usize),
        }
    }
}

impl<'a> Pruner<'a> {
    /// Get the next type of data with anything older than its target retention left to delete.
    ///
    /// If there is one, returns the type of data to delete (either consensus data or derived
    /// state) and the exclusive height bound of what may be deleted.
    fn next_target_bound(&self) -> Option<(PruneCategory, u64)> {
        // Delete the oldest batch which is older than its target retention; whether state or
        // consensus data. All else equal, we always delete state before the corresponding consensus
        // data, to honor the dependency (state is derived from corresponding consensus data).
        if let Some(bound) = self.state.next_target_bound() {
            return Some((PruneCategory::State, bound));
        }
        self.data
            .next_target_bound()
            .map(|bound| (PruneCategory::Data, bound))
    }

    /// Get the next type of data with anything past its target retention left to delete, to
    /// reclaim space.
    ///
    /// Returns the exclusive height bound given by the minimum retention for that type of data.
    fn next_extra_bound(&self) -> Option<(PruneCategory, u64)> {
        if let Some(bound) = self.state.next_extra_bound() {
            return Some((PruneCategory::State, bound));
        }
        self.data
            .next_extra_bound()
            .map(|bound| (PruneCategory::Data, bound))
    }

    fn prune_state(&self, category: PruneCategory) -> &PruneState {
        match category {
            PruneCategory::State => &self.state,
            PruneCategory::Data => &self.data,
        }
    }

    fn set_pruned_height(&mut self, category: PruneCategory, height: u64) {
        match category {
            PruneCategory::State => self.state.min_height = height + 1,
            PruneCategory::Data => self.data.min_height = height + 1,
        }
    }
}

impl SqlStorage {
    pub fn pool(&self) -> Pool<Db> {
        self.pool.clone()
    }

    /// Connect to a remote database.
    pub async fn connect(
        mut config: Config,
        connection_type: StorageConnectionType,
    ) -> Result<Self, Error> {
        let metrics = PrometheusMetrics::default();
        let pool_metrics = PoolMetrics::new(&*metrics.subgroup("sql".into()));
        let pruned_heights = PrunedHeightMetrics::new(&*metrics.subgroup("pruner".into()));
        let strip_metrics = StripMetrics::new(&*metrics.subgroup("signature_stripping".into()));

        let pool = match connection_type {
            StorageConnectionType::Query if Db::KIND == DbKind::Postgres => {
                config.pool_opt_query.clone()
            },
            StorageConnectionType::Query | StorageConnectionType::Sequencer => {
                config.pool_opt.clone()
            },
        };

        let pruner_cfg = config.pruner_cfg;
        let serializable_retry_config = config.serializable_retry_config;

        // Only reuse the same pool if we're using sqlite
        if Db::KIND == DbKind::Sqlite || connection_type == StorageConnectionType::Sequencer {
            // re-use the same pool if present and return early
            if let Some(pool) = config.pool {
                return Ok(Self {
                    metrics,
                    pool_metrics,
                    pruned_heights,
                    strip_metrics,
                    pool,
                    pruner_cfg,
                    serializable_retry_config,
                    pruned_height_initialized: Default::default(),
                });
            }
        } else if config.pool.is_some() {
            tracing::info!("not reusing existing pool for query connection");
        }

        let schema = config.schema;
        let pool = Db::session_hooks(pool, schema.clone());

        if config.reset {
            Db::delete_file(&config.db_opt)?;
        }

        let pool = pool.connect_with(config.db_opt).await?;

        // Create or connect to the schema for this query service.
        let mut conn = pool.acquire().await?;

        if Db::KIND == DbKind::Postgres {
            // Disable statement timeout for migrations, as they can take a long time
            query("SET statement_timeout = 0")
                .execute(conn.as_mut())
                .await?;

            if config.reset {
                query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                    .execute(conn.as_mut())
                    .await?;
            }

            query(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))
                .execute(conn.as_mut())
                .await?;
        }

        // Get migrations and interleave with custom migrations, sorting by version number.
        validate_migrations(&mut config.migrations)?;
        let migrations =
            add_custom_migrations(default_migrations(), config.migrations).collect::<Vec<_>>();

        // Get a migration runner. Depending on the config, we can either use this to actually run
        // the migrations or just check if the database is up to date.
        let runner = refinery::Runner::new(&migrations).set_grouped(true);

        if config.no_migrations {
            // We've been asked not to run any migrations. Abort if the DB is not already up to
            // date.
            let last_applied = runner
                .get_last_applied_migration_async(&mut Migrator::from(&mut conn))
                .await?;
            let last_expected = migrations.last();
            if last_applied.as_ref() != last_expected {
                return Err(Error::msg(format!(
                    "DB is out of date: last applied migration is {last_applied:?}, but expected \
                     {last_expected:?}"
                )));
            }
        } else {
            // Run migrations using `refinery`.
            match runner.run_async(&mut Migrator::from(&mut conn)).await {
                Ok(report) => {
                    tracing::info!("ran DB migrations: {report:?}");
                },
                Err(err) => {
                    tracing::error!("DB migrations failed: {:?}", err.report());
                    Err(err)?;
                },
            }
        }

        if config.archive {
            // If running in archive mode, ensure the pruned height is set to 0, so the fetcher will
            // reconstruct previously pruned data.
            query("DELETE FROM pruned_height WHERE id = $1")
                .bind(Transaction::<Write>::PRUNED_HEIGHT_ID)
                .execute(conn.as_mut())
                .await?;
        }

        conn.close().await?;

        let storage = Self {
            pool,
            pool_metrics,
            pruned_heights,
            strip_metrics,
            metrics,
            pruner_cfg,
            serializable_retry_config,
            pruned_height_initialized: Default::default(),
        };
        // Before the state writer can start: it resumes from the head, and the heights it rewrites
        // have to come under a pruning batch again. The pruner's first run is an interval away.
        storage.state_prune_start().await?;
        Ok(storage)
    }
}

/// Like [`is_serialization_conflict_err`] but also logs concurrent DB sessions for diagnostics.
fn serialization_conflict_with_diag<E: std::fmt::Display>(
    pool: Pool<Db>,
    op: &'static str,
) -> impl FnMut(&E) -> bool {
    let mut first = true;
    move |err| {
        if is_serialization_conflict_err(err) {
            if first {
                first = false;
                Db::log_conflict_sessions(pool.clone(), op);
            }
            true
        } else {
            false
        }
    }
}

#[async_trait]
impl SerializableRetry for SqlStorage {
    async fn serializable_retry<T, E, F, Fut>(&self, op: &'static str, f: F) -> Result<T, E>
    where
        T: Send,
        E: std::fmt::Display + Send,
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, E>> + Send,
    {
        if self.serializable_retry_config.pg_stat_diag {
            self.serializable_retry_config
                .retry_if(op, serialization_conflict_with_diag(self.pool(), op), f)
                .await
        } else {
            self.serializable_retry_config
                .retry_if(op, is_serialization_conflict_err, f)
                .await
        }
    }
}

impl PrunerConfig for SqlStorage {
    fn set_pruning_config(&mut self, cfg: PrunerCfg) {
        self.pruner_cfg = Some(cfg);
    }

    fn get_pruning_config(&self) -> Option<PrunerCfg> {
        self.pruner_cfg.clone()
    }
}

impl HasMetrics for SqlStorage {
    fn metrics(&self) -> &PrometheusMetrics {
        &self.metrics
    }
}

impl SqlStorage {
    async fn prune_write(&self) -> anyhow::Result<Transaction<Prune>> {
        Transaction::new(&self.pool, self.pool_metrics.clone()).await
    }

    /// Open a transaction for a deferred-migration batch.
    ///
    /// Backfill transactions run under READ COMMITTED on Postgres so long-running batches don't
    /// trip SSI predicate-lock conflicts against concurrent consensus writes. See [`Backfill`].
    pub async fn backfill(&self) -> anyhow::Result<Transaction<Backfill>> {
        Transaction::new(&self.pool, self.pool_metrics.clone()).await
    }

    /// Delete every row of the transaction and payload totals and give their space back to the
    /// disk. Returns whether there were any.
    ///
    /// For a node without an aggregator, which keeps no totals, to drop the ones an earlier run
    /// left. Nothing else may read or write the totals meanwhile.
    ///
    /// On Postgres it truncates the table. That returns the table and its index at once and writes
    /// almost no WAL, where deleted rows would stay in the index until a `VACUUM FULL`.
    ///
    /// On SQLite it deletes the newest heights first, at most `heights` heights per transaction.
    /// After each transaction it gives the freed pages back with an incremental vacuum and pauses,
    /// so that the write lock, which consensus shares, is free most of the time. The rows left at
    /// any point are the totals of every height from genesis up to some height, so an aggregator
    /// started later resumes from them.
    pub async fn delete_aggregates(&self, heights: u64) -> anyhow::Result<bool> {
        let Some(top) = with_retries("reading the totals' heights", || {
            self.highest_aggregate_height(u64::MAX)
        })
        .await?
        else {
            return Ok(false);
        };
        match Db::KIND {
            DbKind::Postgres => {
                with_retries("truncating the totals", || self.truncate_aggregates()).await?
            },
            DbKind::Sqlite => self.delete_aggregates_from(top, heights.max(1)).await?,
        }
        Ok(true)
    }

    /// Delete the totals from height `top` down, `heights` heights per transaction, each followed
    /// by an incremental vacuum and a pause.
    async fn delete_aggregates_from(&self, top: u64, heights: u64) -> anyhow::Result<()> {
        let vacuum_pages = self.vacuum_pages();
        let mut top = Some(top);
        let mut rows = 0;
        let mut batches = 0u64;
        while let Some(height) = top {
            rows += with_retries("deleting totals", || {
                self.delete_newest_aggregates(height, heights)
            })
            .await?;
            with_retries("vacuuming deleted totals", || self.vacuum(vacuum_pages)).await?;
            // Below the heights just deleted, which also skips any gap in the heights.
            top = match height.checked_sub(heights) {
                Some(below) => {
                    with_retries("reading the totals' heights", || {
                        self.highest_aggregate_height(below)
                    })
                    .await?
                },
                None => None,
            };
            batches += 1;
            if batches.is_multiple_of(100) {
                tracing::info!(
                    target: "announce",
                    rows,
                    batches,
                    "deleting transaction and payload totals"
                );
            }
            if top.is_some() {
                sleep(AGGREGATE_DELETE_PAUSE).await;
            }
        }
        Ok(())
    }

    /// Delete every row of the totals in one transaction, on Postgres.
    async fn truncate_aggregates(&self) -> anyhow::Result<()> {
        let mut tx = self
            .prune_write()
            .await
            .context("opening transaction to truncate totals")?;
        query("TRUNCATE aggregate")
            .execute(tx.as_mut())
            .await
            .context("truncating totals")?;
        tx.commit().await.context("committing truncated totals")
    }

    /// The highest height of the totals at or below `at_most`, if any.
    async fn highest_aggregate_height(&self, at_most: u64) -> anyhow::Result<Option<u64>> {
        let mut tx = self
            .read()
            .await
            .context("opening transaction to read the totals' heights")?;
        let (height,): (Option<i64>,) =
            query_as("SELECT max(height) FROM aggregate WHERE height <= $1")
                .bind(i64::try_from(at_most).unwrap_or(i64::MAX))
                .fetch_one(tx.as_mut())
                .await
                .context("reading the totals' heights")?;
        Ok(height.map(|height| height as u64))
    }

    /// Delete the rows of the `heights` heights of the totals from `top` down in one transaction,
    /// and return how many rows were deleted.
    ///
    /// Both ends of the range are bound values: Postgres then searches the primary key, where a
    /// bound it cannot estimate, such as a subquery, makes it scan the whole table.
    async fn delete_newest_aggregates(&self, top: u64, heights: u64) -> anyhow::Result<u64> {
        let top = i64::try_from(top).unwrap_or(i64::MAX);
        let bottom = top.saturating_sub(i64::try_from(heights).unwrap_or(i64::MAX));
        let mut tx = self
            .prune_write()
            .await
            .context("opening transaction to delete totals")?;
        let res = query("DELETE FROM aggregate WHERE height > $1 AND height <= $2")
            .bind(bottom)
            .bind(top)
            .execute(tx.as_mut())
            .await
            .context("deleting totals")?;
        tx.commit().await.context("committing deleted totals")?;
        Ok(res.rows_affected())
    }

    async fn new_pruner<'a>(&'a self) -> anyhow::Result<Pruner<'a>> {
        let cfg = self
            .pruner_cfg
            .as_ref()
            .context("pruning config not found")?;
        let now = Utc::now().timestamp();

        let min_height = {
            let mut tx = self
                .read()
                .await
                .context("opening transaction to load the pruned height")?;
            self.load_pruned_height(&mut tx, PruneCategory::Data)
                .await?
                .map_or(0, |pruned| pruned + 1)
        };
        let (state_min_height, state_head) = self.state_prune_start().await?;
        Ok(Pruner {
            data: PruneState {
                min_height,
                target_height: self
                    .get_height_by_timestamp(now - (cfg.target_retention().as_secs()) as i64)
                    .await
                    .context("getting height for target retention")?
                    .map_or(min_height, |to_prune| to_prune + 1),
                minimum_retention_height: self
                    .get_height_by_timestamp(now - (cfg.minimum_retention().as_secs()) as i64)
                    .await
                    .context("getting height for minimum retention")?
                    .map_or(min_height, |to_prune| to_prune + 1),
            },
            // State is never pruned to or past the state head. The state writer resumes from the
            // head snapshot and reads it to catch up, and pruning to a height makes every snapshot
            // below it unreadable, so a writer that has fallen behind holds the state pruner back
            // instead of being overtaken by it.
            state: PruneState {
                min_height: state_min_height,
                target_height: min(
                    state_head,
                    self.get_height_by_timestamp(
                        now - (cfg.state_target_retention().as_secs()) as i64,
                    )
                    .await
                    .context("getting height for state target retention")?
                    .map_or(state_min_height, |to_prune| to_prune + 1),
                ),
                minimum_retention_height: min(
                    state_head,
                    self.get_height_by_timestamp(
                        now - (cfg.state_minimum_retention().as_secs()) as i64,
                    )
                    .await
                    .context("getting height for state minimum retention")?
                    .map_or(state_min_height, |to_prune| to_prune + 1),
                ),
            },
            cfg,
            extra_pruning: false,
        })
    }

    /// The first height the state pruner may delete, with the state head.
    ///
    /// The state writer resumes from the head and the pruner never passes it, so the cursor sits
    /// below the head. A cursor at or above it was stamped by a run from before that bound, while
    /// the writer was behind. The writer then rewrites every height from the head on, and a batch
    /// only collects the versions its own window supersedes, so pruning has to see those heights
    /// again: the cursor is lowered to just below the head, and pruning resumes from there.
    /// `connect` does this before the writer can start; each run repeats it as a backstop.
    async fn state_prune_start(&self) -> anyhow::Result<(u64, u64)> {
        let (pruned, head) = {
            let mut tx = self
                .read()
                .await
                .context("opening transaction to load state heights")?;
            (
                self.load_pruned_height(&mut tx, PruneCategory::State)
                    .await?,
                tx.get_last_state_height().await? as u64,
            )
        };
        match pruned {
            Some(pruned) if pruned >= head && head > 0 => {
                tracing::warn!(
                    pruned,
                    head,
                    "state pruned height is at or above the state head; resuming from the head"
                );
                let mut tx = self
                    .prune_write()
                    .await
                    .context("opening transaction to lower the state pruned height")?;
                tx.save_state_pruned_height(head - 1).await?;
                tx.commit()
                    .await
                    .context("committing the state pruned height")?;
                self.pruned_heights.set(PruneCategory::State, head - 1);
                Ok((head, head))
            },
            _ => Ok((pruned.map_or(0, |pruned| pruned + 1), head)),
        }
    }

    /// Choose the next `category` batch below `bound`, as the inclusive window `(from, to)`.
    ///
    /// `from` is the category's cursor. `to` comes from probing storage for the first height at or
    /// above the cursor that has any rows, so that a span of heights with nothing to delete is
    /// consumed in one batch. Certificates and payloads can make a data batch large, so it is also
    /// bounded in bytes.
    async fn next_batch_window(
        &self,
        pruner: &Pruner<'_>,
        category: PruneCategory,
        bound: u64,
    ) -> anyhow::Result<(u64, u64)> {
        let from = pruner.prune_state(category).min_height;
        let mut tx = self
            .read()
            .await
            .context("opening transaction to find next pruning batch")?;
        let first_present = match category {
            PruneCategory::Data => tx.first_header_height_from(from).await?,
            PruneCategory::State => {
                tx.first_state_height_from(pruner.cfg.state_tables(), from)
                    .await?
            },
        };
        let mut to = PruneState::batch_end(bound, pruner.cfg.batch_size(), first_present);
        if let (PruneCategory::Data, Some(first)) = (category, first_present) {
            to = tx
                .last_height_within(first, to, pruner.cfg.batch_bytes())
                .await?;
        }
        Ok((from, to))
    }

    #[instrument(skip(self, pruner))]
    async fn prune_batch(
        &self,
        pruner: &mut Pruner<'_>,
        category: PruneCategory,
        from: u64,
        to: u64,
    ) -> anyhow::Result<()> {
        tracing::info!("pruning batch");
        match category {
            PruneCategory::Data => self.prune_data_batch(pruner.cfg, to).await?,
            PruneCategory::State => self.prune_state_batch(pruner.cfg, from, to).await?,
        }
        pruner.set_pruned_height(category, to);
        Ok(())
    }

    async fn prune_data_batch(&self, cfg: &PrunerCfg, to: u64) -> anyhow::Result<()> {
        // Update pruned height first so the fetcher does not try to fetch data that we are about to
        // delete.
        self.set_pruned_height(to).await?;

        let mut tx = self
            .prune_write()
            .await
            .context("opening pruning transaction")?;
        let cert2_limit = cfg.batch_size().saturating_mul(CERT2_PRUNE_FACTOR);
        tx.delete_batch(to, cert2_limit).await?;
        tx.commit().await.context("committing deleted batch")
    }

    /// Record `height` as the data pruned height, without deleting anything: data at or below it
    /// counts as pruned, and is never fetched. A height below the recorded one leaves it as is.
    async fn set_pruned_height(&self, height: u64) -> anyhow::Result<()> {
        let mut tx = self
            .write()
            .await
            .context("opening transaction for pruned height")?;
        let stored = tx.save_pruned_height(height).await?;
        tx.commit().await.context("committing pruned height")?;
        self.pruned_heights.set(PruneCategory::Data, stored);
        Ok(())
    }

    /// Whether the database has neither pruned nor stored a block above genesis. A pruned height of
    /// 0 still counts: the first pruner run can delete the genesis block before the first decide.
    async fn is_fresh(&self) -> anyhow::Result<bool> {
        let mut tx = self.read().await.context("opening transaction")?;
        let pruned = self
            .load_pruned_height(&mut tx, PruneCategory::Data)
            .await?;
        let (highest,) = query_as::<(Option<i64>,)>("SELECT max(height) FROM header")
            .fetch_one(tx.as_mut())
            .await
            .context("loading the highest block")?;
        Ok(pruned.is_none_or(|pruned| pruned == 0) && highest.is_none_or(|height| height == 0))
    }

    /// State is never fetched from peers, so unlike data the marker need not commit first.
    async fn prune_state_batch(&self, cfg: &PrunerCfg, from: u64, to: u64) -> anyhow::Result<()> {
        if cfg.state_tables().is_empty() {
            return Ok(());
        }

        let mut tx = self
            .prune_write()
            .await
            .context("opening transaction to delete state")?;
        tx.delete_state_batch(cfg.state_tables(), from, to).await?;
        tx.save_state_pruned_height(to).await?;
        tx.commit().await.context("committing deleted state")?;
        self.pruned_heights.set(PruneCategory::State, to);
        Ok(())
    }

    async fn load_pruned_height(
        &self,
        tx: &mut Transaction<Read>,
        category: PruneCategory,
    ) -> anyhow::Result<Option<u64>> {
        let pruned = match category {
            PruneCategory::Data => tx.load_pruned_height().await?,
            PruneCategory::State => tx.load_state_pruned_height().await?,
        };
        // Setting the gauge only on commit would leave it at zero after a restart, for good once
        // the cutoff stops moving.
        if let Some(pruned) = pruned {
            self.pruned_heights.set(category, pruned);
        }
        Ok(pruned)
    }

    /// Prune merklized state below `height`, never within `min_retention` of the state head and
    /// never past it, since the state writer resumes from there. Consensus data is untouched.
    pub async fn prune_state_below(
        &self,
        height: u64,
        min_retention: u64,
        cfg: &PrunerCfg,
    ) -> anyhow::Result<()> {
        let (min_height, head) = self.state_prune_start().await?;

        let target = min(height, head.saturating_sub(min_retention));
        if min_height >= target {
            tracing::debug!(
                head,
                target,
                from = min_height,
                "no archived state to prune"
            );
            return Ok(());
        }

        tracing::info!(head, target, from = min_height, "pruning archived state");
        let mut from = min_height;
        let mut batches = 0u64;
        while let Some(to) = next_batch(from, cfg.batch_size(), target) {
            let mut backoff = ExponentialBuilder::default().with_max_times(10).build();
            loop {
                match self.prune_state_batch(cfg, from, to).await {
                    Ok(()) => break,
                    Err(err) => match backoff.next() {
                        Some(delay) => {
                            tracing::warn!(%err, to, "retrying archived state batch");
                            sleep(delay).await;
                        },
                        None => return Err(err),
                    },
                }
            }
            from = to + 1;
            sleep(Duration::from_secs(1)).await;

            batches += 1;
            if batches.is_multiple_of(100) {
                tracing::info!(
                    target: "announce",
                    pruned_height = to,
                    target,
                    batches,
                    "state pruning progress"
                );
                self.vacuum(cfg.incremental_vacuum_pages()).await?;
            }
        }
        self.vacuum(cfg.incremental_vacuum_pages()).await?;
        tracing::warn!(
            pruned_height = from - 1,
            head,
            batches,
            "archived state pruning finished"
        );
        Ok(())
    }

    async fn get_disk_usage(&self) -> anyhow::Result<u64> {
        let mut tx = self.read().await?;

        let query = match Db::KIND {
            DbKind::Sqlite => {
                "
            SELECT( (SELECT page_count FROM pragma_page_count) * (SELECT * FROM pragma_page_size)) \
                 AS total_bytes"
            },
            DbKind::Postgres => "SELECT pg_database_size(current_database())",
        };

        let row = tx.fetch_one(query).await.context("getting disk usage")?;
        let size: i64 = row.get(0);

        Ok(size as u64)
    }

    /// The pages to give back after each batch of a deletion that runs apart from the pruner.
    fn vacuum_pages(&self) -> u64 {
        self.pruner_cfg.as_ref().map_or_else(
            || PrunerCfg::default().incremental_vacuum_pages(),
            |cfg| cfg.incremental_vacuum_pages(),
        )
    }

    /// No-op on Postgres: no incremental vacuum, and a full one is too expensive to schedule.
    async fn vacuum(&self, pages: u64) -> anyhow::Result<()> {
        if Db::KIND == DbKind::Postgres {
            return Ok(());
        }
        let mut conn = self.pool().acquire().await?;
        query(&format!("PRAGMA incremental_vacuum({pages})"))
            .execute(conn.as_mut())
            .await
            .context("triggering vacuum")?;
        conn.close().await?;
        Ok(())
    }

    async fn get_height_by_timestamp(&self, timestamp: i64) -> QueryResult<Option<u64>> {
        let mut tx = self.read().await.map_err(|err| QueryError::Error {
            message: err.to_string(),
        })?;

        // We order by timestamp and then height, even though logically this is no different than
        // just ordering by height, since timestamps are monotonic. The reason is that this order
        // allows the query planner to efficiently solve the where clause and presort the results
        // based on the timestamp index. The remaining sort on height, which guarantees a unique
        // block if multiple blocks have the same timestamp, is very efficient, because there are
        // never more than a handful of blocks with the same timestamp.
        let Some((height,)) = query_as::<(i64,)>(
            "SELECT height FROM header
              WHERE timestamp <= $1
              ORDER BY timestamp DESC, height DESC
              LIMIT 1",
        )
        .bind(timestamp)
        .fetch_optional(tx.as_mut())
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(height as u64))
    }

    /// Get the stored VID share for a given block, if one exists.
    pub async fn get_vid_share<Types>(&self, block_id: BlockId<Types>) -> QueryResult<VidShare>
    where
        Types: NodeType,
        Header<Types>: QueryableHeader<Types>,
    {
        let mut tx = self.read().await.map_err(|err| QueryError::Error {
            message: err.to_string(),
        })?;
        let share = tx.vid_share(block_id).await?;
        Ok(share)
    }

    /// Get the stored VID common data for a given block, if one exists.
    pub async fn get_vid_common<Types: NodeType>(
        &self,
        block_id: BlockId<Types>,
    ) -> QueryResult<VidCommonQueryData<Types>>
    where
        <Types as NodeType>::BlockPayload: QueryablePayload<Types>,
        <Types as NodeType>::BlockHeader: QueryableHeader<Types>,
    {
        let mut tx = self.read().await.map_err(|err| QueryError::Error {
            message: err.to_string(),
        })?;
        let common = tx.get_vid_common(block_id).await?;
        Ok(common)
    }

    /// Get the stored VID common metadata for a given block, if one exists.
    pub async fn get_vid_common_metadata<Types: NodeType>(
        &self,
        block_id: BlockId<Types>,
    ) -> QueryResult<VidCommonMetadata<Types>>
    where
        <Types as NodeType>::BlockPayload: QueryablePayload<Types>,
        <Types as NodeType>::BlockHeader: QueryableHeader<Types>,
    {
        let mut tx = self.read().await.map_err(|err| QueryError::Error {
            message: err.to_string(),
        })?;
        let common = tx.get_vid_common_metadata(block_id).await?;
        Ok(common)
    }
}

#[async_trait]
impl PruneStorage for SqlStorage {
    type Pruner<'a> = Option<Pruner<'a>>;

    /// Note: The prune operation may not immediately free up space even after rows are deleted.
    /// This is because a vacuum operation may be necessary to reclaim more space.
    /// PostgreSQL already performs auto vacuuming, so we are not including it here
    /// as running a vacuum operation can be resource-intensive.
    #[instrument(skip(self))]
    async fn prune<'a>(&'a self, pruner: &mut Option<Pruner<'a>>) -> anyhow::Result<Option<u64>> {
        let pruner = match pruner {
            Some(pruner) => pruner,
            None => pruner.get_or_insert(self.new_pruner().await?),
        };

        // Prune data exceeding target retention in batches
        if let Some((category, bound)) = pruner.next_target_bound() {
            tracing::info!("pruning to target retention");
            let (from, to) = self.next_batch_window(pruner, category, bound).await?;
            self.prune_batch(pruner, category, from, to).await?;
            return Ok(Some(to));
        }

        // If threshold is set, prune data exceeding minimum retention in batches. This parameter is
        // needed for SQL storage as there is no direct way to get free space.
        let Some(threshold) = pruner.cfg.pruning_threshold() else {
            return Ok(None);
        };
        let usage = self.get_disk_usage().await?;

        // Pruning beyond the target retention is triggered when usage exceeds the threshold.
        if usage > threshold {
            tracing::info!(usage, threshold, "Disk usage exceeds pruning threshold");
            pruner.extra_pruning = true;
        }
        if !pruner.extra_pruning {
            return Ok(None);
        }

        // Once extra pruning is triggered, we continue until the usage ratio drops below
        // `max_usage`.
        if (usage as f64 / threshold as f64) <= (f64::from(pruner.cfg.max_usage()) / 10000.0) {
            tracing::info!(
                usage,
                threshold,
                "space reclaimed makes usage less than threshold"
            );
            return Ok(None);
        }

        // Prune the next extra batch if possible.
        let Some((category, bound)) = pruner.next_extra_bound() else {
            return Ok(None);
        };

        tracing::info!("pruning beyond target retention");
        let (from, to) = self.next_batch_window(pruner, category, bound).await?;
        self.prune_batch(pruner, category, from, to).await?;
        self.vacuum(pruner.cfg.incremental_vacuum_pages()).await?;
        Ok(Some(to))
    }

    async fn delete_leftover_aggregates(&self) -> anyhow::Result<bool> {
        self.delete_aggregates(AGGREGATE_DELETE_HEIGHTS).await
    }

    async fn init_pruned_height(&self, height: u64) -> anyhow::Result<()> {
        if height == 0
            || self.pruner_cfg.is_none()
            || self.pruned_height_initialized.load(Ordering::Acquire)
        {
            return Ok(());
        }
        if height > 1 && self.is_fresh().await? {
            self.set_pruned_height(height - 1)
                .await
                .context("marking the blocks below the first block as pruned")?;
            tracing::info!(height, "fresh pruned database starts at its first block");
        }
        self.pruned_height_initialized
            .store(true, Ordering::Release);
        Ok(())
    }
}

impl VersionedDataSource for SqlStorage {
    type Transaction<'a>
        = Transaction<Write>
    where
        Self: 'a;
    type ReadOnly<'a>
        = Transaction<Read>
    where
        Self: 'a;

    async fn write(&self) -> anyhow::Result<Transaction<Write>> {
        Transaction::new(&self.pool, self.pool_metrics.clone()).await
    }

    async fn read(&self) -> anyhow::Result<Transaction<Read>> {
        Transaction::new(&self.pool, self.pool_metrics.clone()).await
    }
}

// These tests start `postgres` from PATH, which doesn't work on Windows.
#[cfg(all(any(test, feature = "testing"), not(target_os = "windows")))]
pub mod testing {
    use refinery::Migration;

    pub use super::super::tmp_db::TmpDb;
    use super::{Backend as _, Db, DbKind};

    #[cfg(test)]
    #[async_trait::async_trait]
    impl crate::testing::consensus::TestSqlDb for TmpDb {
        type Storage = super::SqlStorage;

        async fn init() -> Self {
            TmpDb::init().await
        }

        async fn storage(&self) -> anyhow::Result<super::SqlStorage> {
            super::SqlStorage::connect(self.config(), super::StorageConnectionType::Query).await
        }

        async fn pruning_storage(
            &self,
            cfg: super::PrunerCfg,
        ) -> anyhow::Result<super::SqlStorage> {
            super::SqlStorage::connect(
                self.config().pruner_cfg(cfg)?,
                super::StorageConnectionType::Query,
            )
            .await
        }

        async fn archive_storage(&self) -> anyhow::Result<super::SqlStorage> {
            super::SqlStorage::connect(self.config().archive(), super::StorageConnectionType::Query)
                .await
        }
    }

    /// The migrations a [`TmpDb`] applies on top of the default schema.
    pub(crate) fn test_migrations() -> Vec<Migration> {
        Vec::from([Migration::unapplied(
            "V101__create_test_merkle_tree_table.sql",
            &TestMerkleTreeMigration::create("test_tree"),
        )
        .unwrap()])
    }

    pub struct TestMerkleTreeMigration;

    impl TestMerkleTreeMigration {
        fn create(name: &str) -> String {
            let (bit_vec, binary, hash_pk, root_stored_column) = match Db::KIND {
                DbKind::Sqlite => (
                    "TEXT",
                    "BLOB",
                    "INTEGER PRIMARY KEY AUTOINCREMENT",
                    " (json_extract(data, '$.test_merkle_tree_root'))",
                ),
                DbKind::Postgres => (
                    "BIT(8)",
                    "BYTEA",
                    "BIGSERIAL PRIMARY KEY",
                    "(data->>'test_merkle_tree_root')",
                ),
            };

            format!(
                "CREATE TABLE IF NOT EXISTS hash
            (
                id {hash_pk},
                value {binary}  NOT NULL UNIQUE
            );

            ALTER TABLE header
            ADD column test_merkle_tree_root text
            GENERATED ALWAYS as {root_stored_column} STORED;

            CREATE TABLE {name}
            (
                path JSONB NOT NULL,
                created BIGINT NOT NULL,
                hash_id BIGINT NOT NULL,
                children JSONB,
                children_bitvec {bit_vec},
                idx JSONB,
                entry JSONB,
                PRIMARY KEY (path, created)
            );
            CREATE INDEX {name}_created ON {name} (created);"
            )
        }
    }
}

// These tests start `postgres` from PATH, which doesn't work on Windows.
#[cfg(all(test, not(target_os = "windows")))]
mod test {
    use std::{ops::RangeInclusive, time::Duration};

    use hotshot_example_types::{
        node_types::TEST_VERSIONS,
        state_types::{TestInstanceState, TestValidatedState},
    };
    use hotshot_types::{
        simple_certificate::Certificate2, slh_dsa::SignaturesDigest,
        traits::signature_key::SchemeId,
    };
    use jf_merkle_tree_compat::{
        MerkleTreeScheme, ToTraversalPath, UniversalMerkleTreeScheme, prelude::UniversalMerkleTree,
    };
    use tokio::time::sleep;

    use super::{queries::signatures::CertificateSource, testing::TmpDb, *};
    use crate::{
        availability::{BlockQueryData, LeafId, LeafQueryData},
        data_source::storage::{
            MerklizedStateStorage, UpdateAvailabilityStorage, pruning::PrunedHeightStorage,
        },
        merklized_state::{MerklizedState, Snapshot, UpdateStateData},
        testing::{
            chain::{EPOCH_HEIGHT, MockChain, NUM_NODES},
            mocks::{MockMerkleTree, MockTypes},
        },
    };

    impl SqlStorage {
        async fn get_minimum_height(&self) -> QueryResult<Option<u64>> {
            let mut tx = self.read().await.map_err(|err| QueryError::Error {
                message: err.to_string(),
            })?;
            let (Some(height),) =
                query_as::<(Option<i64>,)>("SELECT MIN(height) as height FROM header")
                    .fetch_one(tx.as_mut())
                    .await?
            else {
                return Ok(None);
            };
            Ok(Some(height as u64))
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_migrations() {
        let db = TmpDb::init().await;
        let cfg = db.config();

        let connect = |migrations: bool, custom_migrations| {
            let cfg = cfg.clone();
            async move {
                let mut cfg = cfg.migrations(custom_migrations);
                if !migrations {
                    cfg = cfg.no_migrations();
                }
                let client = SqlStorage::connect(cfg, StorageConnectionType::Query).await?;
                Ok::<_, Error>(client)
            }
        };

        // Connecting with migrations disabled should fail if the database is not already up to date
        // (since we've just created a fresh database, it isn't).
        let err = connect(false, vec![]).await.unwrap_err();
        tracing::info!("connecting without running migrations failed as expected: {err}");

        // Now connect and run migrations to bring the database up to date.
        connect(true, vec![]).await.unwrap();
        // Now connecting without migrations should work.
        connect(false, vec![]).await.unwrap();

        // Connect with some custom migrations, to advance the schema even further. Pass in the
        // custom migrations out of order; they should still execute in order of version number.
        // The SQL commands used here will fail if not run in order.
        let migrations = vec![
            Migration::unapplied(
                "V9999__create_test_table.sql",
                "ALTER TABLE test ADD COLUMN data INTEGER;",
            )
            .unwrap(),
            Migration::unapplied(
                "V9998__create_test_table.sql",
                "CREATE TABLE test (x bigint);",
            )
            .unwrap(),
        ];
        connect(true, migrations.clone()).await.unwrap();

        // Connect using the default schema (no custom migrations) and not running migrations. This
        // should fail because the database is _ahead_ of the client in terms of schema.
        let err = connect(false, vec![]).await.unwrap_err();
        tracing::info!("connecting without running migrations failed as expected: {err}");

        // Connecting with the customized schema should work even without running migrations.
        connect(true, migrations).await.unwrap();
    }

    async fn vacuum(storage: &SqlStorage) {
        let query = match Db::KIND {
            DbKind::Sqlite => "PRAGMA incremental_vacuum(16000)",
            DbKind::Postgres => "VACUUM",
        };
        storage
            .pool
            .acquire()
            .await
            .unwrap()
            .execute(query)
            .await
            .unwrap();
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_target_period_pruning() {
        let db = TmpDb::init().await;
        let cfg = db.config();

        let mut storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .unwrap();
        let mut leaf = LeafQueryData::<MockTypes>::genesis(
            &TestValidatedState::default(),
            &TestInstanceState::default(),
            TEST_VERSIONS.test,
        )
        .await;
        // insert some mock data
        for i in 0..20 {
            leaf.leaf.block_header_mut().block_number = i;
            leaf.leaf.block_header_mut().timestamp = Utc::now().timestamp() as u64;
            let mut tx = storage.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.commit().await.unwrap();
        }

        let height_before_pruning = storage.get_minimum_height().await.unwrap().unwrap();

        // Set pruner config to default which has minimum retention set to 1 day
        storage.set_pruning_config(PrunerCfg::new());
        // No data will be pruned
        let pruned_height = storage.prune(&mut Default::default()).await.unwrap();

        // Vacuum the database to reclaim space.
        // This is necessary to ensure the test passes.
        // Note: We don't perform a vacuum after each pruner run in production because the auto vacuum job handles it automatically.
        vacuum(&storage).await;
        // Pruned height should be none
        assert!(pruned_height.is_none());

        let height_after_pruning = storage.get_minimum_height().await.unwrap().unwrap();

        assert_eq!(
            height_after_pruning, height_before_pruning,
            "some data has been pruned"
        );

        // Set pruner config to target retention set to 1s
        storage.set_pruning_config(PrunerCfg::new().with_target_retention(Duration::from_secs(1)));
        sleep(Duration::from_secs(2)).await;
        let usage_before_pruning = storage.get_disk_usage().await.unwrap();
        // All of the data is now older than 1s.
        // This would prune all the data as the target retention is set to 1s
        let pruned_height = storage.prune(&mut Default::default()).await.unwrap();
        // Vacuum the database to reclaim space.
        // This is necessary to ensure the test passes.
        // Note: We don't perform a vacuum after each pruner run in production because the auto vacuum job handles it automatically.
        vacuum(&storage).await;

        // Pruned height should be some
        assert!(pruned_height.is_some());
        let usage_after_pruning = storage.get_disk_usage().await.unwrap();
        // All the tables should be empty
        // counting rows in header table
        let header_rows = storage
            .read()
            .await
            .unwrap()
            .fetch_one("select count(*) as count from header")
            .await
            .unwrap()
            .get::<i64, _>("count");
        // the table should be empty
        assert_eq!(header_rows, 0);

        // counting rows in leaf table.
        // Deleting rows from header table would delete rows in all the tables
        // as each of table implement "ON DELETE CASCADE" fk constraint with the header table.
        let leaf_rows = storage
            .read()
            .await
            .unwrap()
            .fetch_one("select count(*) as count from leaf")
            .await
            .unwrap()
            .get::<i64, _>("count");
        // the table should be empty
        assert_eq!(leaf_rows, 0);

        assert!(
            usage_before_pruning > usage_after_pruning,
            " disk usage should decrease after pruning"
        )
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_merklized_state_pruning() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        let num_blocks = 10_000u64;
        let mut test_tree: UniversalMerkleTree<_, _, _, 8, _> =
            MockMerkleTree::new(MockMerkleTree::tree_height());

        // Insert entries and merkle nodes for each block height.
        let mut tx = storage.write().await.unwrap();
        for height in 0..num_blocks {
            test_tree.update(height as usize, height as usize).unwrap();

            let test_data = serde_json::json!({
                MockMerkleTree::header_state_commitment_field():
                    serde_json::to_value(test_tree.commitment()).unwrap()
            });
            tx.upsert(
                "header",
                [
                    "height",
                    "hash",
                    "payload_hash",
                    "timestamp",
                    "data",
                    "ns_table",
                ],
                ["height"],
                [(
                    height as i64,
                    format!("hash{height}"),
                    "ph".to_string(),
                    0,
                    test_data,
                    "ns".to_string(),
                )],
            )
            .await
            .unwrap();

            let (_, proof) = test_tree.lookup(height as usize).expect_ok().unwrap();
            let traversal_path = <usize as ToTraversalPath<8>>::to_traversal_path(
                &(height as usize),
                test_tree.height(),
            );
            UpdateStateData::<_, MockMerkleTree, 8>::insert_merkle_nodes(
                &mut tx,
                proof.clone(),
                traversal_path,
                height,
            )
            .await
            .unwrap();
        }
        UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(
            &mut tx,
            num_blocks as usize,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        // Prune up to height 500, keeping only the newest version of each node.
        let prune_height = 5678u64;
        let mut tx = storage.prune_write().await.unwrap();
        tx.delete_state_batch(vec!["test_tree".to_string()], 0, prune_height)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // Verify no paths have multiple versions at or below the prune height.
        let mut tx = storage.read().await.unwrap();
        let (duplicates,) = query_as::<(i64,)>(
            "SELECT count(*) FROM (SELECT count(*) FROM test_tree WHERE created <= $1 GROUP BY \
             path HAVING count(*) > 1) AS s",
        )
        .bind(prune_height as i64)
        .fetch_one(tx.as_mut())
        .await
        .unwrap();
        assert_eq!(
            duplicates, 0,
            "found {duplicates} paths with duplicate versions at or below prune height"
        );

        // Verify get_path still works for the latest snapshot and returns correct proofs.
        let commitment = test_tree.commitment();
        let mut tx = storage.read().await.unwrap();
        for key in 0..num_blocks as usize {
            let proof = MerklizedStateStorage::<MockTypes, MockMerkleTree, 8>::get_path(
                &mut tx,
                Snapshot::Index(num_blocks - 1),
                key,
            )
            .await
            .unwrap_or_else(|e| panic!("get_path failed for key {key} after pruning: {e:#}"));
            assert_eq!(
                proof.elem(),
                Some(&key),
                "proof for key {key} has wrong element: {:?}",
                proof.elem()
            );
            MockMerkleTree::verify(commitment, key, &proof)
                .unwrap()
                .unwrap();
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_windowed_state_pruning_matches_unbounded_delete() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let table = MockMerkleTree::state_type();

        // Mix appends, which are never superseded, with rewrites of a few hot keys, and leave some
        // heights without state so windows get skipped.
        let heights = 300u64;
        let mut tree: UniversalMerkleTree<_, _, _, 8, _> =
            MockMerkleTree::new(MockMerkleTree::tree_height());
        let mut tx = storage.write().await.unwrap();
        for height in (0..=heights).filter(|height| height % 13 != 0) {
            let key = if height % 3 == 0 {
                (height % 4) as usize
            } else {
                height as usize
            };
            tree.update(key, height as usize).unwrap();
            let (_, proof) = tree.lookup(key).expect_ok().unwrap();
            let path = <usize as ToTraversalPath<8>>::to_traversal_path(&key, tree.height());
            UpdateStateData::<_, MockMerkleTree, 8>::insert_merkle_nodes(
                &mut tx, proof, path, height,
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();

        let prune_height = 250u64;
        let mut tx = storage.write().await.unwrap();
        query(&format!(
            "CREATE TABLE expected AS SELECT path, created FROM {table} AS t
             WHERE NOT (
               t.created <= $1
               AND EXISTS (
                 SELECT 1 FROM {table} AS t2
                 WHERE t2.path = t.path AND t2.created > t.created AND t2.created <= $1
               )
             )"
        ))
        .bind(prune_height as i64)
        .execute(tx.as_mut())
        .await
        .unwrap();
        let (expected,) = query_as::<(i64,)>("SELECT count(*) FROM expected")
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        let (total,) = query_as::<(i64,)>(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        assert!(
            total > expected,
            "the unbounded delete would remove nothing"
        );
        tx.commit().await.unwrap();

        let batch_size = 7;
        for from in (0..=prune_height).step_by(batch_size) {
            let to = min(from + batch_size as u64 - 1, prune_height);
            let mut tx = storage.prune_write().await.unwrap();
            tx.delete_state_batch([table], from, to).await.unwrap();
            tx.commit().await.unwrap();
        }

        let mut tx = storage.read().await.unwrap();
        for (lhs, rhs) in [(table, "expected"), ("expected", table)] {
            let (diff,) = query_as::<(i64,)>(&format!(
                "SELECT count(*) FROM (
                   SELECT path, created FROM {lhs} EXCEPT SELECT path, created FROM {rhs}
                 ) AS d"
            ))
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
            assert_eq!(diff, 0, "{diff} rows in {lhs} missing from {rhs}");
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_minimum_retention_pruning() {
        let db = TmpDb::init().await;

        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut leaf = LeafQueryData::<MockTypes>::genesis(
            &TestValidatedState::default(),
            &TestInstanceState::default(),
            TEST_VERSIONS.test,
        )
        .await;
        // insert some mock data
        for i in 0..20 {
            leaf.leaf.block_header_mut().block_number = i;
            leaf.leaf.block_header_mut().timestamp = Utc::now().timestamp() as u64;
            let mut tx = storage.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.commit().await.unwrap();
        }

        let height_before_pruning = storage.get_minimum_height().await.unwrap().unwrap();
        let cfg = PrunerCfg::new();
        // Set pruning_threshold to 1
        // SQL storage size is more than 1000 bytes even without any data indexed
        // This would mean that the threshold would always be greater than the disk usage
        // However, minimum retention is set to 24 hours by default so the data would not be pruned
        storage.set_pruning_config(cfg.clone().with_pruning_threshold(1));
        println!("{:?}", storage.get_pruning_config().unwrap());
        // Pruning would not delete any data
        // All the data is younger than minimum retention period even though the usage > threshold
        let pruned_height = storage.prune(&mut Default::default()).await.unwrap();
        // Vacuum the database to reclaim space.
        // This is necessary to ensure the test passes.
        // Note: We don't perform a vacuum after each pruner run in production because the auto vacuum job handles it automatically.
        vacuum(&storage).await;

        // Pruned height should be none
        assert!(pruned_height.is_none());

        let height_after_pruning = storage.get_minimum_height().await.unwrap().unwrap();

        assert_eq!(
            height_after_pruning, height_before_pruning,
            "some data has been pruned"
        );

        // Change minimum retention to 1s
        storage.set_pruning_config(
            cfg.with_minimum_retention(Duration::from_secs(1))
                .with_pruning_threshold(1),
        );
        // sleep for 2s to make sure the data is older than minimum retention
        sleep(Duration::from_secs(2)).await;
        // This would prune all the data
        let pruned_height = storage.prune(&mut Default::default()).await.unwrap();
        // Vacuum the database to reclaim space.
        // This is necessary to ensure the test passes.
        // Note: We don't perform a vacuum after each pruner run in production because the auto vacuum job handles it automatically.
        vacuum(&storage).await;

        // Pruned height should be some
        assert!(pruned_height.is_some());
        // All the tables should be empty
        // counting rows in header table
        let header_rows = storage
            .read()
            .await
            .unwrap()
            .fetch_one("select count(*) as count from header")
            .await
            .unwrap()
            .get::<i64, _>("count");
        // the table should be empty
        assert_eq!(header_rows, 0);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_payload_pruning() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        storage.set_pruning_config(Default::default());

        // Insert some mock data.
        let mut leaf = LeafQueryData::<MockTypes>::genesis(
            &TestValidatedState::default(),
            &TestInstanceState::default(),
            TEST_VERSIONS.test,
        )
        .await;
        let block = BlockQueryData::<MockTypes>::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        let vid = VidCommonQueryData::<MockTypes>::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        {
            let mut tx = storage.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.insert_block(&block).await.unwrap();
            tx.insert_vid(&vid, None).await.unwrap();
            tx.commit().await.unwrap();
        }

        // Insert a second leaf sharing the same payload.
        leaf.leaf.block_header_mut().block_number += 1;
        {
            let mut tx = storage.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.commit().await.unwrap();
        }
        {
            let mut tx = storage.read().await.unwrap();
            let (num_payloads,): (i64,) = query_as("SELECT count(*) FROM payload")
                .fetch_one(tx.as_mut())
                .await
                .unwrap();
            assert_eq!(num_payloads, 1);
            let (num_vid,): (i64,) = query_as("SELECT count(*) FROM vid_common")
                .fetch_one(tx.as_mut())
                .await
                .unwrap();
            assert_eq!(num_vid, 1);
        }

        // Prune the first leaf but not the second (and thus not the payload or VID).
        let mut pruner = Some(Pruner {
            data: PruneState {
                min_height: 0,
                target_height: 1,
                minimum_retention_height: 1,
            },
            state: PruneState {
                min_height: 0,
                target_height: 0,
                minimum_retention_height: 0,
            },
            cfg: &Default::default(),
            extra_pruning: false,
        });
        let pruned_height = storage.prune(&mut pruner).await.unwrap();
        tracing::info!(?pruned_height, "first pruning run complete");
        {
            let mut tx = storage.read().await.unwrap();

            // First block is pruned.
            let err = tx
                .get_block(BlockId::<MockTypes>::Number(0))
                .await
                .unwrap_err();
            assert!(matches!(err, QueryError::NotFound), "{err:#}");
            let err = tx
                .get_vid_common(BlockId::<MockTypes>::Number(0))
                .await
                .unwrap_err();
            assert!(matches!(err, QueryError::NotFound), "{err:#}");

            // Second block is still available.
            assert_eq!(
                tx.get_block(BlockId::<MockTypes>::Number(1)).await.unwrap(),
                BlockQueryData::new(leaf.header().clone(), block.payload)
            );
            assert_eq!(
                tx.get_vid_common(BlockId::<MockTypes>::Number(1))
                    .await
                    .unwrap(),
                VidCommonQueryData::new(leaf.header().clone(), vid.common)
            );

            let (num_payloads,): (i64,) = query_as("SELECT count(*) FROM payload")
                .fetch_one(tx.as_mut())
                .await
                .unwrap();
            assert_eq!(num_payloads, 1);

            let (num_vid,): (i64,) = query_as("SELECT count(*) FROM vid_common")
                .fetch_one(tx.as_mut())
                .await
                .unwrap();
            assert_eq!(num_vid, 1);
        }

        // Now prune the second leaf, ensuring the payload and VID get deleted as well.
        pruner.as_mut().unwrap().data.target_height = 2;
        let pruned_height = storage.prune(&mut pruner).await.unwrap();
        tracing::info!(?pruned_height, "second pruning run complete");

        let mut tx = storage.read().await.unwrap();
        for i in 0..2 {
            let err = tx
                .get_block(BlockId::<MockTypes>::Number(i))
                .await
                .unwrap_err();
            assert!(matches!(err, QueryError::NotFound), "{err:#}");

            let err = tx
                .get_vid_common(BlockId::<MockTypes>::Number(i))
                .await
                .unwrap_err();
            assert!(matches!(err, QueryError::NotFound), "{err:#}");
        }
        let (num_payloads,): (i64,) = query_as("SELECT count(*) FROM payload")
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        assert_eq!(num_payloads, 0);

        let (num_vid,): (i64,) = query_as("SELECT count(*) FROM vid_common")
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        assert_eq!(num_vid, 0);
    }

    async fn count_rows(storage: &SqlStorage, table: &str) -> i64 {
        let mut tx = storage.read().await.unwrap();
        let sql = format!("SELECT count(*) FROM {table}");
        let (count,) = query_as::<(i64,)>(&sql)
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        count
    }

    /// A pruner run deletes the cert2s at the heights it prunes, and keeps the ones above.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning() {
        let db = TmpDb::init().await;
        let (storage, chain) = storage_with_sparse_cert2s(&db).await;

        let cfg = PrunerCfg::default();
        let mut pruner = Some(data_pruner(&cfg, 3));
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(2));
        assert_eq!(count_rows(&storage, "leaf2").await, 2);

        let mut tx = storage.read().await.unwrap();
        let cert2_1: Option<Certificate2<MockTypes>> = tx.load_cert2(1).await.unwrap();
        assert_eq!(cert2_1, None);
        let cert2_2: Option<Certificate2<MockTypes>> = tx.load_cert2(2).await.unwrap();
        assert_eq!(cert2_2, None);
        let cert2_4: Option<Certificate2<MockTypes>> = tx.load_cert2(4).await.unwrap();
        assert_eq!(cert2_4, Some(cert2_at(&chain, 4)));
        let earliest: Option<Certificate2<MockTypes>> = tx.load_earliest_cert2(0).await.unwrap();
        assert_eq!(earliest, Some(cert2_at(&chain, 4)));
    }

    /// A later pruner run, which starts above genesis, deletes the cert2s at its heights too.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning_later_run() {
        let db = TmpDb::init().await;
        let (storage, _) = storage_with_sparse_cert2s(&db).await;

        let cfg = PrunerCfg::default();
        let mut pruner = Some(data_pruner(&cfg, 3));
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(2));
        pruner.as_mut().unwrap().data.target_height = 5;
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(4));

        assert_eq!(count_rows(&storage, "leaf2").await, 0);
        assert_eq!(count_rows(&storage, "cert2").await, 0);
    }

    /// A pruner run deletes the signatures of the leaves and cert2s it prunes, and keeps the ones
    /// above.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_certificate_signatures_pruning() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        storage.set_pruning_config(Default::default());
        let mut chain = MockChain::signed(NUM_NODES, EPOCH_HEIGHT, SchemeId::SlhDsa).await;
        chain.push_empty(4).await;
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf_range(chain.blocks().iter().map(|block| &block.leaf))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        insert_cert2s(&storage, &chain, 1..=4).await;
        // Two rows for each leaf from height 2 on, and one for each cert2.
        assert_eq!(count_rows(&storage, "certificate_signatures").await, 10);

        let cfg = PrunerCfg::default();
        let mut pruner = Some(data_pruner(&cfg, 4));
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(3));
        assert_eq!(count_rows(&storage, "certificate_signatures").await, 3);

        let mut tx = storage.read().await.unwrap();
        let leaf = tx.get_leaf(LeafId::<MockTypes>::Number(4)).await.unwrap();
        assert_eq!(leaf.leaf(), chain.blocks()[4].leaf.leaf());
        let cert2 = tx.load_cert2(4).await.unwrap();
        assert_eq!(cert2, Some(cert2_at(&chain, 4)));
    }

    /// A batch deletes the backlog of cert2s that older versions left below the pruned height,
    /// when the backlog fits in the batch's cert2 limit but holds more rows than `batch_size` and
    /// is not a multiple of it. The cert2s above the batch stay.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning_backlog_larger_than_batch() {
        let db = TmpDb::init().await;
        let cfg = PrunerCfg::default().with_batch_size(2);
        let (storage, chain) = storage_with_leaves(&db, &cfg, 9).await;
        insert_cert2s(&storage, &chain, [8, 9]).await;

        let mut pruner = Some(data_pruner(&cfg, 6));
        for to in [1, 3, 5] {
            assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(to));
        }
        insert_cert2_backlog(&storage, &chain, 1..=5).await;

        pruner.as_mut().unwrap().data.target_height = 8;
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(7));
        assert_cert2s_pruned_to(&storage, &chain, 7, &[8, 9]).await;
    }

    /// As above, with a backlog of exactly twice `batch_size` rows and no cert2 in the batch.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning_backlog_exact_multiple_of_batch() {
        let db = TmpDb::init().await;
        let cfg = PrunerCfg::default().with_batch_size(2);
        let (storage, chain) = storage_with_leaves(&db, &cfg, 8).await;
        insert_cert2s(&storage, &chain, [7, 8]).await;

        let mut pruner = Some(data_pruner(&cfg, 5));
        for to in [1, 3, 4] {
            assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(to));
        }
        insert_cert2_backlog(&storage, &chain, 1..=4).await;

        pruner.as_mut().unwrap().data.target_height = 7;
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(6));
        assert_cert2s_pruned_to(&storage, &chain, 6, &[7, 8]).await;
    }

    /// A batch deletes a backlog that fits in its cert2 limit together with the cert2s at its own
    /// heights.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning_backlog_with_batch_window() {
        let db = TmpDb::init().await;
        let cfg = PrunerCfg::default().with_batch_size(2);
        let (storage, chain) = storage_with_leaves(&db, &cfg, 8).await;
        insert_cert2s(&storage, &chain, [4, 5, 6, 8]).await;

        let mut pruner = Some(data_pruner(&cfg, 4));
        for to in [1, 3] {
            assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(to));
        }
        insert_cert2_backlog(&storage, &chain, 1..=3).await;

        pruner.as_mut().unwrap().data.target_height = 6;
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(5));
        assert_cert2s_pruned_to(&storage, &chain, 5, &[6, 8]).await;
    }

    /// A batch deletes at most `CERT2_PRUNE_FACTOR * batch_size` cert2s, the lowest first, so a
    /// larger backlog shrinks over several batches. A cert2 at a batch's own height waits until
    /// the backlog below it is gone, and the cert2s above the batch stay.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning_backlog_bounded_per_batch() {
        let db = TmpDb::init().await;
        let cfg = PrunerCfg::default().with_batch_size(1);
        let limit = CERT2_PRUNE_FACTOR * cfg.batch_size();
        // Two full batches of backlog and 3 rows more, so not a multiple of the limit.
        let backlog_end = 2 * limit + 3;
        // In the window of the first batch, in the window of the third batch, and above all
        // batches.
        let window_cert2s = [backlog_end + 1, backlog_end + 3, backlog_end + 5];
        let (storage, chain) = storage_with_leaves(&db, &cfg, (backlog_end + 5) as usize).await;
        insert_cert2s(&storage, &chain, window_cert2s).await;

        let mut pruner = Some(data_pruner(&cfg, backlog_end + 1));
        for to in 0..=backlog_end {
            assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(to));
        }
        insert_cert2_backlog(&storage, &chain, 1..=backlog_end).await;
        let kept_from =
            |lowest: u64| -> Vec<u64> { (lowest..=backlog_end).chain(window_cert2s).collect() };

        pruner.as_mut().unwrap().data.target_height = backlog_end + 4;
        assert_eq!(
            storage.prune(&mut pruner).await.unwrap(),
            Some(backlog_end + 1)
        );
        assert_cert2s_pruned_to(&storage, &chain, limit, &kept_from(limit + 1)).await;

        assert_eq!(
            storage.prune(&mut pruner).await.unwrap(),
            Some(backlog_end + 2)
        );
        assert_cert2s_pruned_to(&storage, &chain, 2 * limit, &kept_from(2 * limit + 1)).await;

        // The rest of the backlog and the cert2s of the first and third windows fit in the limit.
        assert_eq!(
            storage.prune(&mut pruner).await.unwrap(),
            Some(backlog_end + 3)
        );
        assert_cert2s_pruned_to(&storage, &chain, backlog_end + 3, &[backlog_end + 5]).await;
    }

    /// A batch whose window holds no header still deletes the cert2s at or below its end: the
    /// backlog, and a cert2 in the window without a leaf. The cert2 above the batch stays.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_cert2_pruning_batch_without_headers() {
        let db = TmpDb::init().await;
        let cfg = PrunerCfg::default().with_batch_size(2);
        let (storage, mut chain) = storage_with_leaves(&db, &cfg, 3).await;
        // Blocks 4 to 6 are missing, so the batch window 4 to 5 has no header. Block 7 has its
        // leaf, so a header that the batch must not delete exists.
        chain.push_empty(4).await;
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf(&chain.blocks()[7].leaf).await.unwrap();
        tx.commit().await.unwrap();
        insert_cert2s(&storage, &chain, [5, 7]).await;

        let mut pruner = Some(data_pruner(&cfg, 4));
        for to in [1, 3] {
            assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(to));
        }
        insert_cert2_backlog(&storage, &chain, 1..=3).await;
        assert_eq!(count_rows(&storage, "header").await, 1);

        pruner.as_mut().unwrap().data.target_height = 6;
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(5));
        assert_eq!(count_rows(&storage, "header").await, 1);
        assert_cert2s_pruned_to(&storage, &chain, 5, &[7]).await;
    }

    /// Storage with leaves at heights 0 to 4 and cert2s at heights 1, 2 and 4 only: a leaf
    /// finalized indirectly, by the decide of a later leaf, has no cert2 of its own.
    async fn storage_with_sparse_cert2s(db: &TmpDb) -> (SqlStorage, MockChain) {
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        storage.set_pruning_config(Default::default());

        let mut chain = MockChain::new(NUM_NODES, EPOCH_HEIGHT).await;
        chain.push_empty(4).await;
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf_range(chain.blocks().iter().map(|block| &block.leaf))
            .await
            .unwrap();
        for height in [1, 2, 4] {
            tx.insert_cert2(height, cert2_at(&chain, height))
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();

        assert_eq!(count_rows(&storage, "leaf2").await, 5);
        assert_eq!(count_rows(&storage, "cert2").await, 3);
        (storage, chain)
    }

    /// The cert2 finalizing the block at `height`.
    fn cert2_at(chain: &MockChain, height: u64) -> Certificate2<MockTypes> {
        let cert2 = chain.cert2(&chain.blocks()[height as usize]).unwrap();
        assert_eq!(cert2.data.block_number, height);
        cert2
    }

    /// A pruner whose next data batches delete every height below `target_height`.
    fn data_pruner(cfg: &PrunerCfg, target_height: u64) -> Pruner<'_> {
        Pruner {
            data: PruneState {
                min_height: 0,
                target_height,
                minimum_retention_height: target_height,
            },
            state: PruneState {
                min_height: 0,
                target_height: 0,
                minimum_retention_height: 0,
            },
            cfg,
            extra_pruning: false,
        }
    }

    /// Storage with leaves at heights 0 to `tip` and no cert2s, configured to prune with `cfg`.
    async fn storage_with_leaves(
        db: &TmpDb,
        cfg: &PrunerCfg,
        tip: usize,
    ) -> (SqlStorage, MockChain) {
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        storage.set_pruning_config(cfg.clone());

        let mut chain = MockChain::new(NUM_NODES, EPOCH_HEIGHT).await;
        chain.push_empty(tip).await;
        let mut tx = storage.write().await.unwrap();
        tx.insert_leaf_range(chain.blocks().iter().map(|block| &block.leaf))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (storage, chain)
    }

    async fn insert_cert2s(
        storage: &SqlStorage,
        chain: &MockChain,
        heights: impl IntoIterator<Item = u64>,
    ) {
        let mut tx = storage.write().await.unwrap();
        for height in heights {
            tx.insert_cert2(height, cert2_at(chain, height))
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }

    /// Insert cert2s at `heights`, all at or below the pruned height, as a node upgraded from a
    /// version whose pruner never deleted cert2s still has them.
    async fn insert_cert2_backlog(
        storage: &SqlStorage,
        chain: &MockChain,
        heights: RangeInclusive<u64>,
    ) {
        let pruned = storage
            .read()
            .await
            .unwrap()
            .load_pruned_height()
            .await
            .unwrap()
            .unwrap();
        assert!(
            *heights.end() <= pruned,
            "backlog above pruned height {pruned}"
        );

        insert_cert2s(storage, chain, heights.clone()).await;
        let mut tx = storage.read().await.unwrap();
        for height in heights {
            let cert2: Option<Certificate2<MockTypes>> = tx.load_cert2(height).await.unwrap();
            assert_eq!(cert2, Some(cert2_at(chain, height)));
        }
    }

    /// Assert that no cert2 at or below `pruned` is left, and that exactly the cert2s at `kept`,
    /// in ascending order, are left, unchanged.
    async fn assert_cert2s_pruned_to(
        storage: &SqlStorage,
        chain: &MockChain,
        pruned: u64,
        kept: &[u64],
    ) {
        let mut tx = storage.read().await.unwrap();
        for height in 0..=pruned {
            let cert2: Option<Certificate2<MockTypes>> = tx.load_cert2(height).await.unwrap();
            assert_eq!(cert2, None, "cert2 left at height {height}");
        }
        for &height in kept {
            let cert2: Option<Certificate2<MockTypes>> = tx.load_cert2(height).await.unwrap();
            assert_eq!(
                cert2,
                Some(cert2_at(chain, height)),
                "cert2 at height {height}"
            );
        }
        let earliest: Option<Certificate2<MockTypes>> = tx.load_earliest_cert2(0).await.unwrap();
        assert_eq!(
            earliest,
            kept.first().map(|&height| cert2_at(chain, height))
        );
        drop(tx);

        assert_eq!(count_rows(storage, "cert2").await, kept.len() as i64);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_pruning_empty_batch_skips_gc() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let cfg = PrunerCfg::default();
        storage.set_pruning_config(cfg.clone());

        // Insert a block, then orphan its payload and VID common by deleting the header directly.
        let mut leaf = LeafQueryData::<MockTypes>::genesis(
            &TestValidatedState::default(),
            &TestInstanceState::default(),
            TEST_VERSIONS.test,
        )
        .await;
        let block = BlockQueryData::<MockTypes>::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        let vid = VidCommonQueryData::<MockTypes>::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        {
            let mut tx = storage.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.insert_block(&block).await.unwrap();
            tx.insert_vid(&vid, None).await.unwrap();
            tx.commit().await.unwrap();
        }
        {
            let mut tx = storage.write().await.unwrap();
            query("DELETE FROM leaf2 WHERE height = 0")
                .execute(tx.as_mut())
                .await
                .unwrap();
            query("DELETE FROM header WHERE height = 0")
                .execute(tx.as_mut())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        assert_eq!(count_rows(&storage, "payload").await, 1);
        assert_eq!(count_rows(&storage, "vid_common").await, 1);

        let mut pruner = Some(Pruner {
            data: PruneState {
                min_height: 0,
                target_height: 1,
                minimum_retention_height: 1,
            },
            state: PruneState {
                min_height: 0,
                target_height: 0,
                minimum_retention_height: 0,
            },
            cfg: &cfg,
            extra_pruning: false,
        });

        // A batch that deletes no header leaves the orphans alone.
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(0));
        assert_eq!(count_rows(&storage, "payload").await, 1);
        assert_eq!(count_rows(&storage, "vid_common").await, 1);

        // The next batch that deletes a header collects them.
        leaf.leaf.block_header_mut().block_number = 1;
        {
            let mut tx = storage.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.commit().await.unwrap();
        }
        pruner.as_mut().unwrap().data.target_height = 2;
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(1));
        assert_eq!(count_rows(&storage, "payload").await, 0);
        assert_eq!(count_rows(&storage, "vid_common").await, 0);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_pruned_height_storage() {
        let db = TmpDb::init().await;
        let cfg = db.config();

        let storage = SqlStorage::connect(cfg, StorageConnectionType::Query)
            .await
            .unwrap();
        assert!(
            storage
                .read()
                .await
                .unwrap()
                .load_pruned_height()
                .await
                .unwrap()
                .is_none()
        );
        // The last height is lower: a pruner run that started before a fresh pruned start must not
        // move the marker back down.
        for (height, stored) in [(10, 10), (20, 20), (30, 30), (15, 30)] {
            let mut tx = storage.write().await.unwrap();
            assert_eq!(tx.save_pruned_height(height).await.unwrap(), stored);
            tx.commit().await.unwrap();
            assert_eq!(
                storage
                    .read()
                    .await
                    .unwrap()
                    .load_pruned_height()
                    .await
                    .unwrap(),
                Some(stored)
            );
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_archive_clears_data_pruned_height_only() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        let mut tx = storage.write().await.unwrap();
        tx.save_pruned_height(10).await.unwrap();
        tx.commit().await.unwrap();
        let mut tx = storage.prune_write().await.unwrap();
        tx.save_state_pruned_height(20).await.unwrap();
        tx.commit().await.unwrap();
        drop(storage);

        // Archive mode clears the data marker so the fetcher refills pruned data, but keeps the
        // state marker: state is never fetched from peers, and the archive gc owns it.
        let storage = SqlStorage::connect(db.config().archive(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_pruned_height().await.unwrap(), None);
        assert_eq!(tx.load_state_pruned_height().await.unwrap(), Some(20));
    }

    /// Archive mode keeps the state start height, so that an archive node whose state started from
    /// a snapshot can tell that its trees are incomplete.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_archive_keeps_state_start_height() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_state_start_height().await.unwrap(), None);
        drop(tx);
        let mut tx = storage.write().await.unwrap();
        UpdateStateData::<_, MockMerkleTree, 8>::set_state_start_height(&mut tx, 40)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        drop(storage);

        let storage = SqlStorage::connect(db.config().archive(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_state_start_height().await.unwrap(), Some(40));
    }

    fn pruned_height_gauge(storage: &SqlStorage, name: &str) -> usize {
        let pruner_metrics = storage.metrics().get_subgroup(["pruner"]).unwrap();
        pruner_metrics.get_gauge(name).unwrap().get()
    }

    async fn assert_state_pruned_to(storage: &SqlStorage, pruned: Option<u64>, written: u64) {
        let gauge = pruned_height_gauge(storage, "state_height");
        assert_eq!(gauge as u64, pruned.unwrap_or(0));
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_state_pruned_height().await.unwrap(), pruned);
        for height in 1..=written {
            let path = tx
                .get_path(
                    Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(height),
                    0usize,
                )
                .await;
            let readable = pruned.is_none_or(|pruned| height > pruned);
            assert_eq!(path.is_ok(), readable, "height {height}: {:?}", path.err());
        }
        let surviving: Vec<u64> = query_as::<(i64,)>(&format!(
            "SELECT DISTINCT created FROM {} ORDER BY created",
            MockMerkleTree::state_type()
        ))
        .fetch_all(tx.as_mut())
        .await
        .unwrap()
        .into_iter()
        .map(|(created,)| created as u64)
        .collect();
        let expected: Vec<u64> = (pruned.unwrap_or(1)..=written).collect();
        assert_eq!(surviving, expected);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_prune_state_below() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let cfg = PrunerCfg::default()
            .with_batch_size(1)
            .with_state_tables(vec![MockMerkleTree::state_type().into()]);

        storage.prune_state_below(10, 0, &cfg).await.unwrap();
        assert_state_pruned_to(&storage, None, 0).await;

        let heights = 10u64;
        let mut tree: UniversalMerkleTree<_, _, _, 8, _> =
            MockMerkleTree::new(MockMerkleTree::tree_height());
        let mut tx = storage.write().await.unwrap();
        for height in 1..=heights {
            tree.update(0usize, height as usize).unwrap();
            let data = serde_json::json!({
                MockMerkleTree::header_state_commitment_field():
                    serde_json::to_value(tree.commitment()).unwrap()
            });
            tx.upsert(
                "header",
                [
                    "height",
                    "hash",
                    "payload_hash",
                    "timestamp",
                    "data",
                    "ns_table",
                ],
                ["height"],
                [(
                    height as i64,
                    format!("hash{height}"),
                    "ph".to_string(),
                    0,
                    data,
                    "ns".to_string(),
                )],
            )
            .await
            .unwrap();
            let (_, proof) = tree.lookup(0usize).expect_ok().unwrap();
            let path = <usize as ToTraversalPath<8>>::to_traversal_path(&0usize, tree.height());
            UpdateStateData::<_, MockMerkleTree, 8>::insert_merkle_nodes(
                &mut tx, proof, path, height,
            )
            .await
            .unwrap();
        }
        UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(&mut tx, heights as usize)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // Zero, the cutoff before the policy is readable, keeps everything.
        storage.prune_state_below(0, 0, &cfg).await.unwrap();
        assert_state_pruned_to(&storage, None, heights).await;

        // The cutoff itself stays readable, and a zero batch size reads as one.
        storage
            .prune_state_below(4, 0, &cfg.clone().with_batch_size(0))
            .await
            .unwrap();
        assert_state_pruned_to(&storage, Some(3), heights).await;

        // The floor wins over a cutoff past it: head 10, floor 4, so target 6 and marker 5.
        storage.prune_state_below(heights, 4, &cfg).await.unwrap();
        assert_state_pruned_to(&storage, Some(5), heights).await;

        // A cutoff past the head stops one short of it.
        storage.prune_state_below(100, 0, &cfg).await.unwrap();
        assert_state_pruned_to(&storage, Some(9), heights).await;

        let mut tx = storage.read().await.unwrap();
        let (headers,): (i64,) = query_as("SELECT count(*) FROM header")
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        assert_eq!(headers as u64, heights);
        drop(tx);

        // After a restart the gauge reports the stored marker even with nothing left to prune.
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        storage.prune_state_below(100, 0, &cfg).await.unwrap();
        assert_state_pruned_to(&storage, Some(9), heights).await;
        let exported = storage.metrics().export().unwrap();
        assert!(exported.contains("pruner_state_height 9"), "{exported}");
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_separate_state_data_pruning() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        let num_blocks = 10u64;
        let mut test_tree: UniversalMerkleTree<_, _, _, 8, _> =
            MockMerkleTree::new(MockMerkleTree::tree_height());

        // Insert headers (consensus data) and merkle nodes (state) for each block height.
        let mut tx = storage.write().await.unwrap();
        for height in 0..num_blocks {
            test_tree.update(height as usize, height as usize).unwrap();

            let test_data = serde_json::json!({
                MockMerkleTree::header_state_commitment_field():
                    serde_json::to_value(test_tree.commitment()).unwrap()
            });
            tx.upsert(
                "header",
                [
                    "height",
                    "hash",
                    "payload_hash",
                    "timestamp",
                    "data",
                    "ns_table",
                ],
                ["height"],
                [(
                    height as i64,
                    format!("hash{height}"),
                    "ph".to_string(),
                    0,
                    test_data,
                    "ns".to_string(),
                )],
            )
            .await
            .unwrap();

            let (_, proof) = test_tree.lookup(height as usize).expect_ok().unwrap();
            let traversal_path = <usize as ToTraversalPath<8>>::to_traversal_path(
                &(height as usize),
                test_tree.height(),
            );
            UpdateStateData::<_, MockMerkleTree, 8>::insert_merkle_nodes(
                &mut tx,
                proof.clone(),
                traversal_path,
                height,
            )
            .await
            .unwrap();
        }
        UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(
            &mut tx,
            num_blocks as usize,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        // Verify all the data exists
        {
            let mut tx = storage.read().await.unwrap();
            assert_eq!(tx.load_pruned_height().await.unwrap(), None);
            assert_eq!(tx.load_state_pruned_height().await.unwrap(), None);

            for height in 0..num_blocks {
                assert_eq!(
                    query_as::<(i64,)>("SELECT count(*) FROM header WHERE height = $1")
                        .bind(height as i64)
                        .fetch_one(tx.as_mut())
                        .await
                        .unwrap(),
                    (1,)
                );
                for i in 0..=height {
                    tx.get_path(
                        Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(height),
                        i as usize,
                    )
                    .await
                    .unwrap();
                }
            }
        }

        // Configure the pruner to prune state data aggressively, but not consensus data.
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );
        storage.prune(&mut Default::default()).await.unwrap();

        // The headers still exist, but the Merkle state is pruned.
        {
            let mut tx = storage.read().await.unwrap();
            assert_eq!(tx.load_pruned_height().await.unwrap(), None);
            assert_eq!(
                tx.load_state_pruned_height().await.unwrap(),
                Some(num_blocks - 1)
            );
            assert_eq!(pruned_height_gauge(&storage, "data_height"), 0);
            assert_eq!(
                pruned_height_gauge(&storage, "state_height") as u64,
                num_blocks - 1
            );

            for height in 0..num_blocks {
                assert_eq!(
                    query_as::<(i64,)>("SELECT count(*) FROM header WHERE height = $1")
                        .bind(height as i64)
                        .fetch_one(tx.as_mut())
                        .await
                        .unwrap(),
                    (1,)
                );

                for i in 0..=height {
                    let err = tx
                        .get_path(
                            Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(height),
                            i as usize,
                        )
                        .await
                        .unwrap_err();
                    assert!(matches!(err, QueryError::Pruned { .. }), "{err:?}");
                }
            }
        }
    }

    #[test]
    fn test_pruning_batch_end() {
        // No rows at or above the cursor: consume the whole span up to the bound.
        assert_eq!(PruneState::batch_end(5010, 1000, None), 5009);
        // The first rows are at or beyond the bound: same.
        assert_eq!(PruneState::batch_end(5010, 1000, Some(5010)), 5009);
        assert_eq!(PruneState::batch_end(5010, 1000, Some(9000)), 5009);
        // Rows within the bound: a full batch starting at the first row.
        assert_eq!(PruneState::batch_end(5010, 1000, Some(0)), 999);
        assert_eq!(PruneState::batch_end(5010, 1000, Some(1000)), 1999);
        // Rows within the bound but fewer than a batch left: capped by the bound.
        assert_eq!(PruneState::batch_end(5010, 1000, Some(5000)), 5009);
        // Smallest possible bound.
        assert_eq!(PruneState::batch_end(1, 1000, None), 0);
        assert_eq!(PruneState::batch_end(1, 1000, Some(0)), 0);
        // Adding the batch size never overflows.
        assert_eq!(
            PruneState::batch_end(u64::MAX, u64::MAX, Some(u64::MAX - 1)),
            u64::MAX - 1
        );
    }

    /// Insert bare headers (no payload, no state) at the given heights.
    async fn insert_headers(
        tx: &mut Transaction<Write>,
        heights: impl IntoIterator<Item = u64>,
        timestamp: i64,
    ) {
        let rows = heights
            .into_iter()
            .map(|height| {
                (
                    height as i64,
                    format!("hash{height}"),
                    "ph".to_string(),
                    timestamp,
                    serde_json::json!({}),
                    "ns".to_string(),
                )
            })
            .collect::<Vec<_>>();
        tx.upsert(
            "header",
            [
                "height",
                "hash",
                "payload_hash",
                "timestamp",
                "data",
                "ns_table",
            ],
            ["height"],
            rows,
        )
        .await
        .unwrap();
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_pruning_skips_empty_height_spans() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let cfg = PrunerCfg::new().with_batch_size(1000);
        storage.set_pruning_config(cfg.clone());

        // Two clusters of headers separated by a span of heights with no data.
        {
            let mut tx = storage.write().await.unwrap();
            insert_headers(&mut tx, (0..10).chain(5000..5010), 0).await;
            tx.commit().await.unwrap();
        }

        let mut pruner = Some(Pruner {
            data: PruneState {
                min_height: 0,
                target_height: 5010,
                minimum_retention_height: 5010,
            },
            state: PruneState {
                min_height: 0,
                target_height: 0,
                minimum_retention_height: 0,
            },
            cfg: &cfg,
            extra_pruning: false,
        });

        // The first batch covers the first cluster.
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(999));
        assert_eq!(storage.get_minimum_height().await.unwrap(), Some(5000));

        // The empty span is consumed at once, so the second batch covers the second cluster.
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(5009));
        assert_eq!(storage.get_minimum_height().await.unwrap(), None);

        assert_eq!(storage.prune(&mut pruner).await.unwrap(), None);
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_pruned_height().await.unwrap(), Some(5009));
        assert_eq!(pruned_height_gauge(&storage, "data_height"), 5009);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_pruning_batch_is_bounded_in_bytes() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let mut leaf = LeafQueryData::<MockTypes>::genesis(
            &TestValidatedState::default(),
            &TestInstanceState::default(),
            TEST_VERSIONS.test,
        )
        .await;
        let mut tx = storage.write().await.unwrap();
        for height in 0..10 {
            leaf.leaf.block_header_mut().block_number = height;
            tx.insert_leaf(&leaf).await.unwrap();
        }
        // Block 3 alone is over the limit, with signatures that do not compress.
        let signatures = (1..20_000u64)
            .flat_map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes())
            .collect::<Vec<_>>();
        let digest = SignaturesDigest([3; 32]);
        tx.insert_signatures(3, CertificateSource::Leaf, [(digest, signatures)].into())
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let cfg = PrunerCfg::new().with_batch_bytes(100_000);
        storage.set_pruning_config(cfg.clone());
        let mut pruner = Some(Pruner {
            data: PruneState {
                min_height: 0,
                target_height: 10,
                minimum_retention_height: 10,
            },
            state: PruneState {
                min_height: 0,
                target_height: 0,
                minimum_retention_height: 0,
            },
            cfg: &cfg,
            extra_pruning: false,
        });
        let mut batch_ends = vec![];
        while let Some(height) = storage.prune(&mut pruner).await.unwrap() {
            batch_ends.push(height);
        }
        assert_eq!(batch_ends, [2, 3, 9]);
        assert_eq!(storage.get_minimum_height().await.unwrap(), None);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_pruning_without_state_rows() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        // Recent headers for every height, so only state is eligible for pruning, and a state head
        // at the tip but no state rows.
        let num_blocks = 10_000u64;
        {
            let mut tx = storage.write().await.unwrap();
            insert_headers(&mut tx, 0..num_blocks, Utc::now().timestamp()).await;
            UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(
                &mut tx,
                num_blocks as usize,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );
        let mut pruner = Default::default();

        // With nothing to delete, the whole span up to the target is consumed in one batch.
        assert_eq!(
            storage.prune(&mut pruner).await.unwrap(),
            Some(num_blocks - 1)
        );
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), None);

        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_pruned_height().await.unwrap(), None);
        assert_eq!(
            tx.load_state_pruned_height().await.unwrap(),
            Some(num_blocks - 1)
        );
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_pruning_skips_empty_height_spans() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        // Recent headers for every height, so only state is eligible for pruning, and state at a
        // few heights far apart.
        let num_blocks = 10_000u64;
        let state_heights = [0u64, 1, 9000];
        let mut test_tree: UniversalMerkleTree<_, _, _, 8, _> =
            MockMerkleTree::new(MockMerkleTree::tree_height());
        {
            let mut tx = storage.write().await.unwrap();
            insert_headers(&mut tx, 0..num_blocks, Utc::now().timestamp()).await;
            for height in state_heights {
                test_tree.update(height as usize, height as usize).unwrap();
                let (_, proof) = test_tree.lookup(height as usize).expect_ok().unwrap();
                let traversal_path = <usize as ToTraversalPath<8>>::to_traversal_path(
                    &(height as usize),
                    test_tree.height(),
                );
                UpdateStateData::<_, MockMerkleTree, 8>::insert_merkle_nodes(
                    &mut tx,
                    proof,
                    traversal_path,
                    height,
                )
                .await
                .unwrap();
            }
            UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(
                &mut tx,
                num_blocks as usize,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_batch_size(1000)
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );
        let mut pruner = Default::default();

        // The first batch starts at the first state row; the second consumes the empty span up to
        // the next one at once.
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(999));
        assert_eq!(
            storage.prune(&mut pruner).await.unwrap(),
            Some(num_blocks - 1)
        );
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), None);

        // Only the newest version of each node survives; the headers are untouched.
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_pruned_height().await.unwrap(), None);
        assert_eq!(
            tx.load_state_pruned_height().await.unwrap(),
            Some(num_blocks - 1)
        );
        let (duplicates,) = query_as::<(i64,)>(
            "SELECT count(*) FROM (SELECT count(*) FROM test_tree WHERE created <= $1 GROUP BY \
             path HAVING count(*) > 1) AS s",
        )
        .bind((num_blocks - 1) as i64)
        .fetch_one(tx.as_mut())
        .await
        .unwrap();
        assert_eq!(duplicates, 0);
        let (num_headers,) = query_as::<(i64,)>("SELECT count(*) FROM header")
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        assert_eq!(num_headers, num_blocks as i64);
    }

    /// Add `height` to `tree`, then insert its header, carrying the tree's new root, and the
    /// state rows for its path.
    async fn insert_mock_state(
        tx: &mut Transaction<Write>,
        tree: &mut MockMerkleTree,
        height: u64,
        timestamp: i64,
    ) {
        tree.update(height as usize, height as usize).unwrap();
        tx.upsert(
            "header",
            [
                "height",
                "hash",
                "payload_hash",
                "timestamp",
                "data",
                "ns_table",
            ],
            ["height"],
            [(
                height as i64,
                format!("hash{height}"),
                "ph".to_string(),
                timestamp,
                serde_json::json!({
                    MockMerkleTree::header_state_commitment_field():
                        serde_json::to_value(tree.commitment()).unwrap()
                }),
                "ns".to_string(),
            )],
        )
        .await
        .unwrap();
        let (_, proof) = tree.lookup(height as usize).expect_ok().unwrap();
        let traversal_path =
            <usize as ToTraversalPath<8>>::to_traversal_path(&(height as usize), tree.height());
        UpdateStateData::<_, MockMerkleTree, 8>::insert_merkle_nodes(
            tx,
            proof,
            traversal_path,
            height,
        )
        .await
        .unwrap();
    }

    /// The state pruned height is `pruned`, the snapshot at `head` is complete, and the one just
    /// below it is gone.
    async fn assert_state_pruned_below_head(storage: &SqlStorage, head: u64, pruned: u64) {
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_pruned_height().await.unwrap(), None);
        assert_eq!(tx.load_state_pruned_height().await.unwrap(), Some(pruned));
        for key in 0..=head as usize {
            tx.get_path(
                Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(head),
                key,
            )
            .await
            .unwrap_or_else(|err| panic!("head snapshot is missing key {key}: {err:#}"));
        }
        let err = tx
            .get_path(
                Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(head - 1),
                0,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Pruned { .. }), "{err:?}");
    }

    /// Zero retention puts the whole chain past its state retention, but a run still stops below
    /// the state head, which the state writer resumes from. As the writer advances, the cursor
    /// follows it.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_pruning_stops_below_state_head() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        // Recent headers for the whole chain, so only state is eligible for pruning, and state up
        // to a head well below the tip.
        let num_blocks = 100u64;
        let head = 20u64;
        let now = Utc::now().timestamp();
        let mut tree = MockMerkleTree::new(MockMerkleTree::tree_height());
        {
            let mut tx = storage.write().await.unwrap();
            for height in 0..=head {
                insert_mock_state(&mut tx, &mut tree, height, now).await;
            }
            insert_headers(&mut tx, head + 1..num_blocks, now).await;
            UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(&mut tx, head as usize)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );

        let mut pruner = Default::default();
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), Some(head - 1));
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), None);
        assert_state_pruned_below_head(&storage, head, head - 1).await;

        // The writer moves on, and the next run follows it.
        let new_head = 40u64;
        {
            let mut tx = storage.write().await.unwrap();
            for height in head + 1..=new_head {
                insert_mock_state(&mut tx, &mut tree, height, now).await;
            }
            UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(
                &mut tx,
                new_head as usize,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let mut pruner = Default::default();
        assert_eq!(
            storage.prune(&mut pruner).await.unwrap(),
            Some(new_head - 1)
        );
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), None);
        assert_state_pruned_below_head(&storage, new_head, new_head - 1).await;
    }

    /// Without a state head there is no snapshot for the writer to resume from and nothing to
    /// prune, so a run leaves the state cursor alone.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_pruning_noop_without_state_head() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        {
            let mut tx = storage.write().await.unwrap();
            insert_headers(&mut tx, 0..100, Utc::now().timestamp()).await;
            tx.commit().await.unwrap();
        }
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );

        assert_eq!(storage.prune(&mut Default::default()).await.unwrap(), None);
        let mut tx = storage.read().await.unwrap();
        assert_eq!(tx.load_state_pruned_height().await.unwrap(), None);
    }

    /// The newest snapshot stays readable once the pruned height has reached it. A pruner from
    /// before the head bound could stamp past the state head, and the writer has to resume from
    /// that snapshot after a restart.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_head_snapshot_readable_at_pruned_height() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        let head = 10u64;
        let mut tree = MockMerkleTree::new(MockMerkleTree::tree_height());
        {
            let mut tx = storage.write().await.unwrap();
            for height in 0..=head {
                insert_mock_state(&mut tx, &mut tree, height, 0).await;
            }
            UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(&mut tx, head as usize)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        // Stamp past the head, as an unbounded run would have.
        let mut tx = storage.prune_write().await.unwrap();
        tx.save_state_pruned_height(head + 5).await.unwrap();
        tx.commit().await.unwrap();

        let mut tx = storage.read().await.unwrap();
        for key in 0..=head as usize {
            tx.get_path(
                Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(head),
                key,
            )
            .await
            .unwrap_or_else(|err| panic!("head snapshot is missing key {key}: {err:#}"));
        }
        let err = tx
            .get_path(
                Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(head - 1),
                0,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Pruned { .. }), "{err:?}");
    }

    /// `get_path_at` reads a snapshot below the head after the data pruner deleted its header, by
    /// the root the caller gives. It rejects a root the snapshot does not have, and a snapshot at
    /// the state pruned height.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_get_path_at_without_header() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        let head = 5u64;
        let pruned = 1u64;
        let mut tree = MockMerkleTree::new(MockMerkleTree::tree_height());
        let mut roots = vec![];
        {
            let mut tx = storage.write().await.unwrap();
            for height in 0..=head {
                insert_mock_state(&mut tx, &mut tree, height, 0).await;
                roots.push(tree.commitment());
            }
            UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(&mut tx, head as usize)
                .await
                .unwrap();
            query("DELETE FROM header WHERE height < $1")
                .bind(head as i64)
                .execute(tx.as_mut())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let mut tx = storage.prune_write().await.unwrap();
        tx.save_state_pruned_height(pruned).await.unwrap();
        tx.commit().await.unwrap();

        let created = 3u64;
        let key = created as usize;
        let mut tx = storage.read().await.unwrap();
        let err = tx
            .get_path(
                Snapshot::<_, MockMerkleTree, { MockMerkleTree::ARITY }>::Index(created),
                key,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::NotFound), "{err:?}");
        let proof = tx
            .get_path_at::<MockTypes, MockMerkleTree, { MockMerkleTree::ARITY }>(
                created, roots[key], key,
            )
            .await
            .unwrap();
        assert_eq!(proof.elem(), Some(&key));

        // Nothing but `path_at` sees the root here, so this checks its root check alone.
        let err = tx
            .get_path_at::<MockTypes, MockMerkleTree, { MockMerkleTree::ARITY }>(
                created,
                roots[key - 1],
                key,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, QueryError::Error { message } if message.contains("does not match")),
            "{err:?}"
        );

        let err = tx
            .get_path_at::<MockTypes, MockMerkleTree, { MockMerkleTree::ARITY }>(
                pruned,
                roots[pruned as usize],
                pruned as usize,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Pruned { .. }), "{err:?}");
    }

    /// State up to `head`, then pruned past it by a run from before the state pruner was bounded:
    /// every version superseded at or below `stale_cursor` is gone and the cursor is stamped there.
    async fn state_with_stale_cursor(
        storage: &SqlStorage,
        head: u64,
        stale_cursor: u64,
    ) -> MockMerkleTree {
        let mut tree = MockMerkleTree::new(MockMerkleTree::tree_height());
        let now = Utc::now().timestamp();
        let mut tx = storage.write().await.unwrap();
        for height in 0..=head {
            insert_mock_state(&mut tx, &mut tree, height, now).await;
        }
        UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(&mut tx, head as usize)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut tx = storage.prune_write().await.unwrap();
        tx.delete_state_batch([MockMerkleTree::state_type()], 0, stale_cursor)
            .await
            .unwrap();
        tx.save_state_pruned_height(stale_cursor).await.unwrap();
        tx.commit().await.unwrap();
        tree
    }

    /// Advance the state writer from `from` to `head`.
    async fn write_state_to(storage: &SqlStorage, tree: &mut MockMerkleTree, from: u64, head: u64) {
        let now = Utc::now().timestamp();
        let mut tx = storage.write().await.unwrap();
        for height in from..=head {
            insert_mock_state(&mut tx, tree, height, now).await;
        }
        UpdateStateData::<_, MockMerkleTree, 8>::set_last_state_height(&mut tx, head as usize)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    /// Versions at or below `pruned` that another version at or below `pruned` supersedes. A run
    /// that saw every height leaves none.
    async fn superseded_versions_below(storage: &SqlStorage, pruned: u64) -> i64 {
        let table = MockMerkleTree::state_type();
        let mut tx = storage.read().await.unwrap();
        let (count,) = query_as::<(i64,)>(&format!(
            "SELECT count(*) FROM {table} AS t
             WHERE t.created <= $1 AND EXISTS (
               SELECT 1 FROM {table} AS t2
               WHERE t2.path = t.path AND t2.created > t.created AND t2.created <= $1
             )"
        ))
        .bind(pruned as i64)
        .fetch_one(tx.as_mut())
        .await
        .unwrap();
        count
    }

    /// A cursor at or above the head was stamped by a run from before the head bound. The writer
    /// resumes from the head and rewrites every height after it, and a batch only collects what
    /// its own window supersedes, so a run first lowers the cursor to just below the head and then
    /// prunes those heights again as the head moves on, leaving nothing behind.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_state_pruning_resumes_from_head_below_stale_cursor() {
        let db = TmpDb::init().await;
        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let head = 20u64;
        let mut tree = state_with_stale_cursor(&storage, head, 30).await;
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );

        // The first run lowers the cursor and has nothing to delete yet.
        let mut pruner = Default::default();
        assert_eq!(storage.prune(&mut pruner).await.unwrap(), None);
        assert_state_pruned_below_head(&storage, head, head - 1).await;

        // The writer moves past the stale cursor; the next run prunes those heights as well.
        let new_head = 40u64;
        write_state_to(&storage, &mut tree, head + 1, new_head).await;
        let mut pruner = Default::default();
        while storage.prune(&mut pruner).await.unwrap().is_some() {}
        assert_state_pruned_below_head(&storage, new_head, new_head - 1).await;
        assert_eq!(superseded_versions_below(&storage, new_head - 1).await, 0);
    }

    /// The pruner's first run comes a whole interval after startup, and by then the writer has
    /// rewritten heights above the head it resumed from; a repair at that point starts pruning
    /// above those heights and never collects what they supersede. So the cursor is lowered when
    /// the storage connects, before the writer can start. Reconnecting stands in for the restart.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_stale_state_cursor_is_lowered_on_connect() {
        let db = TmpDb::init().await;
        let head = 20u64;
        let mut tree = {
            let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
                .await
                .unwrap();
            state_with_stale_cursor(&storage, head, 30).await
        };

        let mut storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        assert_state_pruned_below_head(&storage, head, head - 1).await;
        storage.set_pruning_config(
            PrunerCfg::default()
                .with_state_target_retention(Duration::ZERO)
                .with_state_tables(vec![MockMerkleTree::state_type().into()]),
        );

        // The writer is past the old head when the pruner first runs, and moves on afterwards.
        write_state_to(&storage, &mut tree, head + 1, 25).await;
        let mut pruner = Default::default();
        while storage.prune(&mut pruner).await.unwrap().is_some() {}
        assert_state_pruned_below_head(&storage, 25, 24).await;
        write_state_to(&storage, &mut tree, 26, 40).await;
        let mut pruner = Default::default();
        while storage.prune(&mut pruner).await.unwrap().is_some() {}
        assert_state_pruned_below_head(&storage, 40, 39).await;
        assert_eq!(superseded_versions_below(&storage, 39).await, 0);
    }

    /// Archive nodes prune state through `prune_state_below`, which lowers a stale cursor the same
    /// way.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_prune_state_below_resumes_from_head_below_stale_cursor() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let cfg = PrunerCfg::default().with_state_tables(vec![MockMerkleTree::state_type().into()]);
        let head = 20u64;
        let mut tree = state_with_stale_cursor(&storage, head, 30).await;

        storage.prune_state_below(u64::MAX, 0, &cfg).await.unwrap();
        assert_state_pruned_below_head(&storage, head, head - 1).await;

        let new_head = 40u64;
        write_state_to(&storage, &mut tree, head + 1, new_head).await;
        storage.prune_state_below(new_head, 0, &cfg).await.unwrap();
        assert_state_pruned_below_head(&storage, new_head, new_head - 1).await;
        assert_eq!(superseded_versions_below(&storage, new_head - 1).await, 0);
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_transaction_upsert_retries() {
        let db = TmpDb::init().await;
        let config = db.config();

        let storage = SqlStorage::connect(config, StorageConnectionType::Query)
            .await
            .unwrap();

        let mut tx = storage.write().await.unwrap();

        // Try to upsert into a table that does not exist.
        // This will fail, so our `upsert` function will enter the retry loop.
        // Since the table does not exist, all retries will eventually
        // fail and we expect an error to be returned.
        //
        // Previously, this case would cause  a panic because we were calling
        // methods on `QueryBuilder` after `.build()` without first
        // calling `.reset()`and according to the sqlx docs, that always panics.
        // Now, since we are properly calling `.reset()` inside `upsert()` for
        // the query builder, the function returns an error instead of panicking.
        tx.upsert("does_not_exist", ["test"], ["test"], [(1_i64,)])
            .await
            .unwrap_err();
    }

    /// [`write_aggregates`] stores totals at heights 0 to `AGGREGATE_HEIGHTS - 1`.
    const AGGREGATE_HEIGHTS: u64 = 10;

    /// Each namespace and the first height whose block has transactions in it. From that height
    /// on, every height has a row for the namespace, as the aggregator writes them.
    const AGGREGATE_NAMESPACES: [(i64, u64); 3] = [(1, 0), (2, 3), (3, 6)];

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_deletes_all_rows() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        // One height per chunk, chunks that do not divide the heights, one that does, and one
        // larger than the table.
        for heights in [1, 3, 4, 5, AGGREGATE_HEIGHTS + 5] {
            write_aggregates(&storage).await;
            assert!(
                delete_all_aggregates(&storage, heights).await,
                "heights {heights}"
            );
            assert_no_aggregates(&storage).await;
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_zero_heights_deletes_all_rows() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        write_aggregates(&storage).await;
        assert!(delete_all_aggregates(&storage, 0).await);
        assert_no_aggregates(&storage).await;
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_empty_table() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        for heights in [0, 1, AGGREGATE_HEIGHTS] {
            assert!(
                !delete_all_aggregates(&storage, heights).await,
                "heights {heights}"
            );
            assert_no_aggregates(&storage).await;
        }
    }

    /// The aggregator writes every height, but `delete_aggregates` deletes every row whatever
    /// heights the table holds, also across gaps wider than a chunk.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_heights_with_gaps() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        for table in [
            [0, 1, 7, 20, 21].as_slice(),
            &[5, 6, 30],
            &[0, 1000, 1001, 5000],
        ] {
            for heights in [1, 2, 3, 25] {
                let rows = totals_at(table);
                insert_aggregate_rows(&storage, &rows).await;
                assert!(
                    delete_all_aggregates(&storage, heights).await,
                    "table {table:?}, heights {heights}"
                );
                assert_no_aggregates(&storage).await;
            }
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_lowest_height_above_zero() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        let tables: [Vec<u64>; 2] = [(6..=13).collect(), (1_000_000..1_000_005).collect()];
        for table in &tables {
            for heights in [1, 3, 8, 20] {
                let rows = totals_at(table);
                insert_aggregate_rows(&storage, &rows).await;
                assert!(
                    delete_all_aggregates(&storage, heights).await,
                    "table {table:?}, heights {heights}"
                );
                assert_no_aggregates(&storage).await;
            }
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_single_height() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        // Heights with one row and with several.
        for height in [0, 2, 41] {
            for heights in [1, 2, AGGREGATE_HEIGHTS] {
                let rows = totals_at(&[height]);
                insert_aggregate_rows(&storage, &rows).await;
                assert!(
                    delete_all_aggregates(&storage, heights).await,
                    "height {height}, heights {heights}"
                );
                assert_no_aggregates(&storage).await;
            }
        }
    }

    /// A chunk wider than any difference of two heights deletes every row, and does not overflow.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_chunk_beyond_i64() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        for heights in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            write_aggregates(&storage).await;
            assert!(
                delete_all_aggregates(&storage, heights).await,
                "heights {heights}"
            );
            assert_no_aggregates(&storage).await;
        }
    }

    /// While `delete_aggregates` runs, the rows left are always every row up to some height, so an
    /// aggregator started at any moment resumes from the right totals.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_keeps_oldest_heights_while_running() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        for heights in [1, 3] {
            write_aggregates(&storage).await;
            watch_delete_all_aggregates(&storage, heights).await;
        }
        insert_aggregate_rows(&storage, &totals_at(&[0, 1, 7, 20, 21])).await;
        watch_delete_all_aggregates(&storage, 3).await;
    }

    /// `delete_aggregates` gives the space of the deleted totals back: on SQLite no free page is
    /// left in the file, and on Postgres the table and its index are back to their empty size.
    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_aggregates_returns_space() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let rows = totals_at(&(0..3000).collect::<Vec<_>>());

        match Db::KIND {
            DbKind::Sqlite => {
                assert_eq!(
                    sqlite_pragma(&storage, "auto_vacuum").await,
                    2,
                    "not incremental"
                );
                // Free pages the migrations left, so that every free page at the end is one the
                // deletion freed.
                vacuum(&storage).await;
                assert_eq!(sqlite_pragma(&storage, "freelist_count").await, 0);
                let empty = sqlite_pragma(&storage, "page_count").await;
                insert_aggregate_rows(&storage, &rows).await;
                let filled = sqlite_pragma(&storage, "page_count").await - empty;
                assert!(filled >= 10, "the totals fill only {filled} pages");

                run_delete_aggregates(&storage, 100).await;

                let free = sqlite_pragma(&storage, "freelist_count").await;
                assert_eq!(
                    free, 0,
                    "{free} free pages are left after deleting totals that filled {filled} pages"
                );
            },
            DbKind::Postgres => {
                insert_aggregate_rows(&storage, &rows).await;
                let (table, index) = aggregate_relation_sizes(&storage).await;
                assert!(
                    table >= 10 * PG_PAGE_SIZE && index > PG_PAGE_SIZE,
                    "the totals fill only {table} bytes of table and {index} bytes of index"
                );

                run_delete_aggregates(&storage, 100).await;

                let (table, index) = aggregate_relation_sizes(&storage).await;
                assert_eq!(
                    table, 0,
                    "table of {table} bytes, index of {index} bytes left"
                );
                assert!(
                    index <= PG_PAGE_SIZE,
                    "table of {table} bytes, index of {index} bytes left"
                );
            },
        }
        assert_no_aggregates(&storage).await;
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_newest_aggregates_deletes_top_heights() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();
        let blocks = write_aggregates(&storage).await;

        // Each chunk starts at the newest height the one before left. The chunks cross the heights
        // where a namespace starts, so their heights have different numbers of rows.
        let mut end = AGGREGATE_HEIGHTS;
        for heights in [3, 1, 2] {
            let new_end = end - heights;
            let kept = aggregate_rows(&storage)
                .await
                .into_iter()
                .filter(|&(height, ..)| (height as u64) < new_end)
                .collect::<Vec<_>>();
            let deleted = (new_end..end).map(rows_at_height).sum::<u64>();

            assert_eq!(
                storage
                    .delete_newest_aggregates(end - 1, heights)
                    .await
                    .unwrap(),
                deleted,
                "heights {new_end}..{end}"
            );
            assert_eq!(
                aggregate_rows(&storage).await,
                kept,
                "heights {new_end}..{end}"
            );
            assert_resumes_after(&storage, &blocks, new_end - 1).await;
            end = new_end;
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_newest_aggregates_more_heights_than_table() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        for heights in [AGGREGATE_HEIGHTS, AGGREGATE_HEIGHTS + 5] {
            write_aggregates(&storage).await;
            let rows = count_rows(&storage, "aggregate").await;
            assert_eq!(
                storage
                    .delete_newest_aggregates(AGGREGATE_HEIGHTS - 1, heights)
                    .await
                    .unwrap(),
                rows as u64,
                "heights {heights}"
            );
            assert_no_aggregates(&storage).await;
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn test_delete_newest_aggregates_empty_table() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Query)
            .await
            .unwrap();

        for heights in [1, AGGREGATE_HEIGHTS] {
            assert_eq!(
                storage
                    .delete_newest_aggregates(AGGREGATE_HEIGHTS - 1, heights)
                    .await
                    .unwrap(),
                0,
                "heights {heights}"
            );
            assert_no_aggregates(&storage).await;
        }
    }

    /// Write the totals of [`aggregate_blocks`] the way the aggregator does: in chunks, each one
    /// starting from the newest totals stored. Returns the blocks.
    async fn write_aggregates(
        storage: &SqlStorage,
    ) -> Vec<crate::availability::PayloadMetadata<MockTypes>> {
        use crate::data_source::storage::{AggregatesStorage, UpdateAggregatesStorage};

        let blocks = aggregate_blocks().await;
        for chunk in blocks.chunks(4) {
            let mut tx = storage.write().await.unwrap();
            let prev = AggregatesStorage::<MockTypes>::load_prev_aggregate(&mut tx)
                .await
                .unwrap()
                .unwrap_or_default();
            tx.update_aggregates(prev, chunk).await.unwrap();
            tx.commit().await.unwrap();
        }
        let rows = (0..AGGREGATE_HEIGHTS).map(rows_at_height).sum::<u64>();
        assert_eq!(count_rows(storage, "aggregate").await as u64, rows);
        blocks
    }

    /// One block per height below [`AGGREGATE_HEIGHTS`]. From its first height on, namespace `ns`
    /// has `ns` transactions in each block, of `ns * (height + 1)` bytes in all.
    async fn aggregate_blocks() -> Vec<crate::availability::PayloadMetadata<MockTypes>> {
        use crate::availability::{NamespaceInfo, NamespaceMap, PayloadMetadata};

        let genesis = PayloadMetadata::from(
            BlockQueryData::<MockTypes>::genesis(
                &Default::default(),
                &Default::default(),
                TEST_VERSIONS.test.base,
            )
            .await,
        );
        (0..AGGREGATE_HEIGHTS)
            .map(|height| {
                let namespaces: NamespaceMap<MockTypes> = AGGREGATE_NAMESPACES
                    .iter()
                    .filter(|&&(_, first)| first <= height)
                    .map(|&(ns, _)| {
                        let info = NamespaceInfo {
                            num_transactions: ns as u64,
                            size: ns as u64 * (height + 1),
                        };
                        (ns, info)
                    })
                    .collect();
                PayloadMetadata {
                    height,
                    num_transactions: namespaces.values().map(|ns| ns.num_transactions).sum(),
                    size: namespaces.values().map(|ns| ns.size).sum(),
                    namespaces,
                    ..genesis.clone()
                }
            })
            .collect()
    }

    /// The number of rows the totals have at `height`: one for all namespaces together, and one for
    /// each namespace that has had transactions by then.
    fn rows_at_height(height: u64) -> u64 {
        let namespaces = AGGREGATE_NAMESPACES
            .iter()
            .filter(|&&(_, first)| first <= height)
            .count();
        1 + namespaces as u64
    }

    /// Every row of the totals as (height, namespace, transactions, bytes), in key order.
    async fn aggregate_rows(storage: &SqlStorage) -> Vec<(i64, i64, i64, i64)> {
        let mut tx = storage.read().await.unwrap();
        query_as(
            "SELECT height, namespace, num_transactions, payload_size FROM aggregate
              ORDER BY height, namespace",
        )
        .fetch_all(tx.as_mut())
        .await
        .unwrap()
    }

    /// Run `delete_aggregates`, and fail instead of hanging if it never finishes.
    async fn delete_all_aggregates(storage: &SqlStorage, heights: u64) -> bool {
        tokio::time::timeout(Duration::from_secs(60), storage.delete_aggregates(heights))
            .await
            .unwrap_or_else(|_| panic!("delete_aggregates({heights}) did not finish"))
            .unwrap()
    }

    /// Run `delete_aggregates`, and fail instead of hanging if it never finishes. Unlike
    /// [`delete_all_aggregates`], it does not look at what `delete_aggregates` returns.
    async fn run_delete_aggregates(storage: &SqlStorage, heights: u64) {
        tokio::time::timeout(Duration::from_secs(60), storage.delete_aggregates(heights))
            .await
            .unwrap_or_else(|_| panic!("delete_aggregates({heights}) did not finish"))
            .unwrap();
    }

    /// The size of a Postgres page, and of an empty B-tree index, which is only its metapage.
    const PG_PAGE_SIZE: i64 = 8192;

    /// The value of the SQLite `PRAGMA {name}`.
    async fn sqlite_pragma(storage: &SqlStorage, name: &str) -> i64 {
        let mut tx = storage.read().await.unwrap();
        let (value,) = query_as::<(i64,)>(&format!("PRAGMA {name}"))
            .fetch_one(tx.as_mut())
            .await
            .unwrap();
        value
    }

    /// The sizes in bytes of the Postgres table of the totals and of its primary key index.
    async fn aggregate_relation_sizes(storage: &SqlStorage) -> (i64, i64) {
        let mut tx = storage.read().await.unwrap();
        query_as("SELECT pg_relation_size('aggregate'), pg_relation_size('aggregate_pkey')")
            .fetch_one(tx.as_mut())
            .await
            .unwrap()
    }

    /// Assert that no totals are left, so an aggregator would start again at genesis.
    async fn assert_no_aggregates(storage: &SqlStorage) {
        use crate::data_source::storage::AggregatesStorage;

        assert_eq!(count_rows(storage, "aggregate").await, 0);
        let mut tx = storage.read().await.unwrap();
        let prev = AggregatesStorage::<MockTypes>::load_prev_aggregate(&mut tx)
            .await
            .unwrap();
        assert_eq!(prev.map(|agg| agg.height), None);
    }

    /// Assert that the newest totals left are the sums over `blocks` up to `height`, so an
    /// aggregator would resume right after `height`.
    async fn assert_resumes_after(
        storage: &SqlStorage,
        blocks: &[crate::availability::PayloadMetadata<MockTypes>],
        height: u64,
    ) {
        use crate::data_source::storage::{Aggregate, AggregatesStorage};

        let mut expected = Aggregate::<MockTypes>::default();
        for block in &blocks[..=height as usize] {
            *expected.num_transactions.entry(None).or_default() += block.num_transactions as usize;
            *expected.payload_size.entry(None).or_default() += block.size as usize;
            for (&ns, info) in &block.namespaces {
                *expected.num_transactions.entry(Some(ns)).or_default() +=
                    info.num_transactions as usize;
                *expected.payload_size.entry(Some(ns)).or_default() += info.size as usize;
            }
        }

        let mut tx = storage.read().await.unwrap();
        let prev = AggregatesStorage::<MockTypes>::load_prev_aggregate(&mut tx)
            .await
            .unwrap()
            .expect("no totals left");
        assert_eq!(prev.height, height as i64);
        assert_eq!(prev.num_transactions, expected.num_transactions);
        assert_eq!(prev.payload_size, expected.payload_size);
    }

    /// Rows of the totals as (height, namespace, transactions, bytes) at each of `heights`: one for
    /// all namespaces together, and one for each of namespaces 1 to `height % 3`, so that heights
    /// have different numbers of rows.
    fn totals_at(heights: &[u64]) -> Vec<(i64, i64, i64, i64)> {
        heights
            .iter()
            .flat_map(|&height| {
                let height = height as i64;
                std::iter::once(-1)
                    .chain(1..=height % 3)
                    .map(move |ns| (height, ns, height + 1, (ns + 2) * (height + 1)))
            })
            .collect()
    }

    /// Insert `rows` into an empty table of the totals, as (height, namespace, transactions,
    /// bytes).
    async fn insert_aggregate_rows(storage: &SqlStorage, rows: &[(i64, i64, i64, i64)]) {
        assert_eq!(count_rows(storage, "aggregate").await, 0);
        let mut tx = storage.write().await.unwrap();
        for &(height, namespace, num_transactions, payload_size) in rows {
            query(
                "INSERT INTO aggregate (height, namespace, num_transactions, payload_size)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(height)
            .bind(namespace)
            .bind(num_transactions)
            .bind(payload_size)
            .execute(tx.as_mut())
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        assert_eq!(aggregate_rows(storage).await, rows);
    }

    /// Run `delete_aggregates` and read the totals again and again until it finishes. Assert that
    /// each read finds the rows there were up to some height, that on SQLite some read finds only
    /// part of them, and that it reports that there were totals.
    async fn watch_delete_all_aggregates(storage: &SqlStorage, heights: u64) {
        let written = aggregate_rows(storage).await;
        let deleting = tokio::spawn({
            let storage = storage.clone();
            async move { storage.delete_aggregates(heights).await }
        });

        let watch = async {
            let mut partial_reads = 0;
            while !deleting.is_finished() {
                let left = aggregate_rows(storage).await;
                let newest = left.last().map(|&(height, ..)| height);
                let oldest_written = written
                    .iter()
                    .copied()
                    .filter(|&(height, ..)| newest.is_some_and(|newest| height <= newest))
                    .collect::<Vec<_>>();
                assert_eq!(left, oldest_written, "heights {heights}");
                if !left.is_empty() && left.len() < written.len() {
                    partial_reads += 1;
                }
                sleep(Duration::from_millis(10)).await;
            }
            partial_reads
        };
        let partial_reads = tokio::time::timeout(Duration::from_secs(60), watch)
            .await
            .unwrap_or_else(|_| panic!("delete_aggregates({heights}) did not finish"));

        // On SQLite each transaction deletes at most `heights` heights, and a pause follows it, so
        // the reads see the table partly deleted. Postgres truncates the table in one step.
        if Db::KIND == DbKind::Sqlite {
            assert!(
                partial_reads > 0,
                "heights {heights}: no read found the table partly deleted"
            );
        }
        assert!(deleting.await.unwrap().unwrap(), "heights {heights}");
        assert_no_aggregates(storage).await;
    }
}
