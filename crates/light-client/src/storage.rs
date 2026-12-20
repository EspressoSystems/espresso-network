#[cfg(feature = "client")]
use std::{
    cmp::min,
    collections::HashMap,
    path::PathBuf,
    str::FromStr,
    sync::atomic::{AtomicI64, Ordering},
    time::Duration,
};
#[cfg(all(unix, feature = "client"))]
use std::{fs::Permissions, os::unix::fs::PermissionsExt};
use std::{future::Future, sync::Arc};

#[cfg(feature = "client")]
use alloy::{hex, primitives::Address};
#[cfg(feature = "client")]
use anyhow::Context;
use anyhow::Result;
#[cfg(feature = "client")]
use derivative::Derivative;
use derive_more::{Display, From};
#[cfg(feature = "client")]
use espresso_types::{BackoffParams, Ratio, v0_3::RegisteredValidator};
use espresso_types::{SeqTypes, StakeTableState};
#[cfg(feature = "client")]
use futures::TryStreamExt;
#[cfg(feature = "client")]
use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
#[cfg(feature = "client")]
use hotshot_query_service::data_source::storage::sql::release_only_idle;
#[cfg(feature = "client")]
use hotshot_query_service_types::HeightIndexed;
use hotshot_query_service_types::availability::{BlockId, LeafId, LeafQueryData};
use hotshot_types::data::EpochNumber;
#[cfg(feature = "client")]
use hotshot_types::{light_client::StateVerKey, signature_key::BLSPubKey, x25519};
#[cfg(feature = "client")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "client")]
use serde_json::Value;
#[cfg(feature = "client")]
use sqlx::{
    ConnectOptions, Executor, PgPool, QueryBuilder, SqlitePool,
    postgres::{PgConnectOptions, PgPoolOptions},
    query, query_as,
    sqlite::SqlitePoolOptions,
};
#[cfg(feature = "client")]
use tempfile::{Builder, TempDir};
#[cfg(feature = "client")]
use tokio::runtime::Handle;
use vbs::version::Version;

/// Different ways to ask the database for a leaf.
#[derive(Clone, Copy, Debug, Display, From)]
pub enum LeafRequest {
    /// Ask for a leaf with a given ID.
    #[display("leaf {_0}")]
    Leaf(LeafId<SeqTypes>),

    /// Ask for the leaf containing a header with a given ID.
    #[display("header {_0}")]
    Header(BlockId<SeqTypes>),
}

/// Maximum number of retries for a failed write before propagating the error.
#[cfg(feature = "client")]
const WRITE_RETRY_MAX: u32 = 5;

/// Backoff for retrying failed writes. Staggered so concurrent writers don't lock-step.
#[cfg(feature = "client")]
const WRITE_BACKOFF: BackoffParams = BackoffParams::new(
    Duration::from_millis(50),
    Duration::from_millis(1_000),
    2,
    Ratio {
        numerator: 5,
        denominator: 10,
    },
);

#[cfg(feature = "client")]
#[derive(Clone, Debug)]
enum DbPool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

/// Expands `$body` once per backend, so each copy type-checks against a concrete sqlx database.
///
/// The closure syntax only keeps rustfmt formatting the body. It is not a closure, so `?` and
/// `return` leave the enclosing function. sqlx's `Any` driver would avoid the expansion but cannot
/// bind JSON.
#[cfg(feature = "client")]
macro_rules! with_pool {
    ($pool:expr, |$p:ident| $body:expr) => {
        match $pool {
            DbPool::Sqlite($p) => $body,
            DbPool::Postgres($p) => $body,
        }
    };
}

/// In-memory LRU recency tracker shared across all clones of a [`SqlStorage`].
///
/// `touch` is called on the read path (pure, no DB write). `drain` is called inside
/// `insert_leaf` to flush pending recency updates as part of the existing write transaction.
/// Held in an `Arc`, so its `Drop` runs exactly once, when the last `SqlStorage` clone is
/// dropped, flushing any touches that no `insert_leaf` persisted (graceful shutdown).
#[cfg(feature = "client")]
#[derive(Debug)]
struct Recency {
    /// Monotonically increasing tick counter. Persisted maximum is seeded at `connect` time so
    /// ticks always exceed any value already stored in the DB after a restart.
    next_tick: AtomicI64,
    /// height -> latest tick; flushed to DB by the next `insert_leaf` or by `Drop`.
    dirty: std::sync::Mutex<HashMap<i64, i64>>,
    /// Pool handle kept alive for the on-drop flush.
    pool: DbPool,
}

#[cfg(feature = "client")]
impl Recency {
    fn touch(&self, height: i64) {
        let t = self.next_tick.fetch_add(1, Ordering::Relaxed);
        self.dirty.lock().unwrap().insert(height, t);
    }

    fn drain(&self) -> Vec<(i64, i64)> {
        self.dirty.lock().unwrap().drain().collect()
    }

    /// Persist drained touches to `last_used`. Best-effort: a failure only degrades GC ranking,
    /// it never corrupts data.
    async fn flush(pool: DbPool, pending: Vec<(i64, i64)>) {
        let res: sqlx::Result<()> = async {
            with_pool!(&pool, |pool| {
                let mut tx = pool.begin().await?;
                for (h, tick) in &pending {
                    query("UPDATE leaf SET last_used = $1 WHERE height = $2")
                        .bind(tick)
                        .bind(h)
                        .execute(tx.as_mut())
                        .await?;
                }
                tx.commit().await
            })
        }
        .await;
        if let Err(err) = res {
            tracing::warn!(%err, "failed to flush LRU recency");
        }
    }
}

#[cfg(feature = "client")]
impl Drop for Recency {
    /// Flush pending read-path touches to the DB on shutdown, best-effort.
    ///
    /// Touches are otherwise only persisted by the next `insert_leaf`; without this, GC after a
    /// restart would rank recently-read leaves by a stale `last_used` and could evict them.
    /// Inside a tokio runtime the flush is spawned, not driven synchronously: blocking the
    /// current thread on the pool's acquire path deadlocks a current-thread runtime, because
    /// acquire depends on tokio timers and tasks that cannot run while the thread is blocked.
    /// A spawned flush may be cancelled by runtime shutdown, losing the pending touches, which
    /// only degrades GC ranking. Outside a runtime the flush is driven to completion here.
    fn drop(&mut self) {
        let pending = self.drain();
        if pending.is_empty() {
            return;
        }
        let flush = Self::flush(self.pool.clone(), pending);
        match Handle::try_current() {
            Ok(handle) => {
                handle.spawn(flush);
            },
            Err(_) => futures::executor::block_on(flush),
        }
    }
}

/// Client-side database for a [`LightClient`].
pub trait Storage: Sized + Send + Sync + 'static {
    /// Create a default, empty instance of the state.
    ///
    /// This is an async, fallible version of [`Default::default`]. If `Self: Default`, this is
    /// equivalent to `ready(Ok(<Self as Default>::default()))`.
    fn default() -> impl Send + Future<Output = Result<Self>>;

    /// Get the number of blocks known to be in the chain.
    ///
    /// This is equivalent to one more than the block number of the latest known block.
    ///
    /// Because the database is not constantly being updated, this may be an underestimate of the
    /// true number of blocks that exist.
    fn block_height(&self) -> impl Send + Future<Output = Result<u64>>;

    /// Get the earliest available leaf which is later than or equal to the requested leaf.
    ///
    /// This will either be the leaf requested, or can be used as the known-finalized endpoint in a
    /// leaf chain proving that requested leaf is finalized (after the requested leaf is fetched
    /// from elsewhere).
    ///
    /// If there is no known leaf later than the requested leaf, the result is [`None`].
    fn leaf_upper_bound(
        &self,
        leaf: impl Into<LeafRequest> + Send,
    ) -> impl Send + Future<Output = Result<Option<LeafQueryData<SeqTypes>>>>;

    /// Get all leaves in the range [start, end)
    fn get_leaves_in_range(
        &self,
        start: u32,
        end: u32,
    ) -> impl Send + Future<Output = Result<Vec<LeafQueryData<SeqTypes>>>>;

    /// Add a leaf to the cache.
    ///
    /// This may result in an older leaf being removed.
    fn insert_leaf(&self, leaf: LeafQueryData<SeqTypes>)
    -> impl Send + Future<Output = Result<()>>;

    /// Get the stake table for the latest epoch which is not later than `epoch`.
    ///
    /// If such a stake table is available in the database, returns the loaded epoch number, the
    /// stake table state, the protocol version of the epoch root header under whose rules that
    /// stake table's active set was selected, and the protocol version of the epoch root header
    /// in the next epoch (used to seed iter 1 of a catchup that resumes from this row).
    fn stake_table_lower_bound(
        &self,
        epoch: EpochNumber,
    ) -> impl Send + Future<Output = Result<Option<(EpochNumber, StakeTableState, Version, Version)>>>;

    /// Add a stake table to the cache.
    ///
    /// `epoch_root_protocol_version` is the protocol version of the epoch root header in epoch
    /// `e-2` (the snapshot point), used so that future cache hits can apply the same active-set
    /// selection rules without re-fetching the root.
    ///
    /// `next_epoch_root_protocol_version` is the protocol version of the epoch root header in
    /// epoch `e-1` (the snapshot point for `e+1`), used so that a future catchup resuming from
    /// this row can seed iter 1's filter version without re-fetching that root.
    fn insert_stake_table(
        &self,
        epoch: EpochNumber,
        stake_table: &StakeTableState,
        epoch_root_protocol_version: Version,
        next_epoch_root_protocol_version: Version,
    ) -> impl Send + Future<Output = Result<()>>;
}

impl<T: Storage> Storage for Arc<T> {
    async fn default() -> Result<Self> {
        Ok(Arc::new(T::default().await?))
    }

    async fn block_height(&self) -> Result<u64> {
        (**self).block_height().await
    }

    async fn leaf_upper_bound(
        &self,
        leaf: impl Into<LeafRequest> + Send,
    ) -> Result<Option<LeafQueryData<SeqTypes>>> {
        (**self).leaf_upper_bound(leaf).await
    }

    async fn get_leaves_in_range(
        &self,
        start: u32,
        end: u32,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        (**self).get_leaves_in_range(start, end).await
    }

    async fn insert_leaf(&self, leaf: LeafQueryData<SeqTypes>) -> Result<()> {
        (**self).insert_leaf(leaf).await
    }

    async fn stake_table_lower_bound(
        &self,
        epoch: EpochNumber,
    ) -> Result<Option<(EpochNumber, StakeTableState, Version, Version)>> {
        (**self).stake_table_lower_bound(epoch).await
    }

    async fn insert_stake_table(
        &self,
        epoch: EpochNumber,
        stake_table: &StakeTableState,
        epoch_root_protocol_version: Version,
        next_epoch_root_protocol_version: Version,
    ) -> Result<()> {
        (**self)
            .insert_stake_table(
                epoch,
                stake_table,
                epoch_root_protocol_version,
                next_epoch_root_protocol_version,
            )
            .await
    }
}

#[cfg(feature = "client")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
pub struct LightClientSqliteOptions {
    /// Maximum number of simultaneous DB connections to allow.
    #[cfg_attr(
        feature = "clap",
        clap(
            long = "light-client-db-num-connections",
            env = "LIGHT_CLIENT_DB_NUM_CONNECTIONS",
            default_value = "5",
        )
    )]
    pub num_connections: u32,

    /// Maximum number of leaves to cache in the local DB.
    #[cfg_attr(
        feature = "clap",
        clap(
            long = "light-client-db-num-leaves",
            env = "LIGHT_CLIENT_DB_NUM_LEAVES",
            default_value = "100",
        )
    )]
    pub num_leaves: u32,

    /// Path at which the light client database is persisted.
    ///
    /// If not present, the database is created in a temporary directory that is removed when the
    /// storage is dropped. Set this in production so cached leaves and stake tables survive
    /// restarts. Postgres-backed query nodes ignore it and keep the light client in the node
    /// database's `light_client` schema.
    #[cfg_attr(
        feature = "clap",
        clap(long = "light-client-db-path", env = "LIGHT_CLIENT_DB_PATH")
    )]
    pub lc_path: Option<PathBuf>,
}

#[cfg(feature = "client")]
impl Default for LightClientSqliteOptions {
    fn default() -> Self {
        Self {
            num_connections: 5,
            num_leaves: 100,
            lc_path: None,
        }
    }
}

#[cfg(feature = "client")]
impl LightClientSqliteOptions {
    /// Create or connect to a database with the given options.
    pub async fn connect(self) -> Result<SqlStorage> {
        let (path, tmp) = match self.lc_path {
            Some(p) => {
                if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("creating parent directory {parent:?}"))?;
                }
                (p, None)
            },
            None => {
                let mut builder = Builder::new();
                builder.prefix("espresso-lc-");
                #[cfg(unix)]
                builder.permissions(Permissions::from_mode(0o700));
                let dir = builder.tempdir().context(
                    "creating temporary directory for light client database; set \
                     LIGHT_CLIENT_DB_PATH to use a persistent location",
                )?;
                let path = dir.path().join("lc.db");
                tracing::warn!(
                    path = %path.display(),
                    "LIGHT_CLIENT_DB_PATH is not set, so the light client database is in a \
                     temporary directory and its leaves and stake tables are lost on restart. Set \
                     LIGHT_CLIENT_DB_PATH to a persistent location"
                );
                (path, Some(Arc::new(dir)))
            },
        };

        let opt = hotshot_query_service::sqlite_options::sqlite_options().filename(&path);
        let pool = SqlitePoolOptions::default()
            .max_connections(self.num_connections)
            .connect_with(opt)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        SqlStorage::new(DbPool::Sqlite(pool), self.num_leaves, tmp).await
    }
}

/// Postgres connection for a light client that shares its node's database.
///
/// The light client's tables live in the `light_client` schema, apart from the query service's
/// own tables. The pool opens up to `num_connections` connections of its own.
#[cfg(feature = "client")]
#[derive(Clone, Derivative)]
#[derivative(Debug)]
pub struct LightClientPostgresOptions {
    // Carries the database password.
    #[derivative(Debug = "ignore")]
    pub connect: PgConnectOptions,
    pub num_connections: u32,
    pub num_leaves: u32,
}

#[cfg(feature = "client")]
impl LightClientPostgresOptions {
    /// Connect, creating the `light_client` schema and its tables if they do not exist.
    pub async fn connect(self) -> Result<SqlStorage> {
        let pool = release_only_idle(PgPoolOptions::new().max_connections(self.num_connections))
            .after_connect(|conn, _| {
                Box::pin(async move {
                    conn.execute("SET search_path TO light_client").await?;
                    Ok(())
                })
            })
            .connect_with(self.connect)
            .await
            .context("connecting to Postgres for the light client")?;
        query("CREATE SCHEMA IF NOT EXISTS light_client")
            .execute(&pool)
            .await?;
        sqlx::migrate!("./migrations-postgres").run(&pool).await?;
        SqlStorage::new(DbPool::Postgres(pool), self.num_leaves, None).await
    }

    /// Drop the `light_client` schema and everything cached in it.
    ///
    /// Run it whenever the node's own database is reset, since the cache is only valid for the
    /// chain it was built from.
    pub async fn reset(connect: &PgConnectOptions) -> Result<()> {
        let mut conn = connect
            .connect()
            .await
            .context("connecting to Postgres to reset the light client")?;
        query("DROP SCHEMA IF EXISTS light_client CASCADE")
            .execute(&mut conn)
            .await?;
        Ok(())
    }
}

/// Where a node keeps its light client database.
#[cfg(feature = "client")]
#[derive(Clone, Debug)]
pub enum LightClientDbOptions {
    Sqlite(LightClientSqliteOptions),
    Postgres(Box<LightClientPostgresOptions>),
}

#[cfg(feature = "client")]
impl Default for LightClientDbOptions {
    fn default() -> Self {
        Self::Sqlite(Default::default())
    }
}

#[cfg(feature = "client")]
impl LightClientDbOptions {
    pub async fn connect(self) -> Result<SqlStorage> {
        match self {
            Self::Sqlite(opt) => opt.connect().await,
            Self::Postgres(opt) => opt.connect().await,
        }
    }
}

/// [`Storage`] backed by SQLite or Postgres.
#[cfg(feature = "client")]
#[derive(Clone, Debug)]
pub struct SqlStorage {
    pool: DbPool,
    num_leaves: u32,
    /// Shared across all clones; all map operations are sync and never held across `.await`.
    recency: Arc<Recency>,
    _tmp: Option<Arc<TempDir>>,
}

#[cfg(feature = "client")]
impl SqlStorage {
    async fn new(pool: DbPool, num_leaves: u32, tmp: Option<Arc<TempDir>>) -> Result<Self> {
        // Seed the tick counter so new ticks always exceed any value persisted in the DB.
        let max_used = with_pool!(&pool, |p| {
            let (max_used,): (i64,) = query_as("SELECT COALESCE(MAX(last_used), 0) FROM leaf")
                .fetch_one(p)
                .await?;
            max_used
        });
        let recency = Arc::new(Recency {
            next_tick: AtomicI64::new(max_used + 1),
            dirty: Default::default(),
            pool: pool.clone(),
        });
        Ok(Self {
            pool,
            num_leaves,
            recency,
            _tmp: tmp,
        })
    }
}

#[cfg(feature = "client")]
impl Storage for SqlStorage {
    async fn default() -> Result<Self> {
        LightClientSqliteOptions::default().connect().await
    }

    async fn block_height(&self) -> Result<u64> {
        with_pool!(&self.pool, |pool| {
            let mut tx = pool.begin().await?;
            let (height,): (i64,) = query_as("SELECT COALESCE(max(height) + 1, 0) FROM leaf")
                .fetch_one(tx.as_mut())
                .await?;
            Ok(u64::try_from(height)?)
        })
    }

    async fn leaf_upper_bound(
        &self,
        id: impl Into<LeafRequest> + Send,
    ) -> Result<Option<LeafQueryData<SeqTypes>>> {
        let id = id.into();
        let row = with_pool!(&self.pool, |pool| {
            let mut q = QueryBuilder::new("SELECT data FROM leaf WHERE ");
            match id {
                LeafRequest::Leaf(LeafId::Number(n)) | LeafRequest::Header(BlockId::Number(n)) => {
                    q.push("height >= ")
                        .push_bind(n as i64)
                        .push(" ORDER BY height");
                },
                LeafRequest::Leaf(LeafId::Hash(h)) => {
                    q.push("hash = ").push_bind(h.to_string());
                },
                LeafRequest::Header(BlockId::Hash(h)) => {
                    q.push("block_hash = ").push_bind(h.to_string());
                },
                LeafRequest::Header(BlockId::PayloadHash(h)) => {
                    q.push("payload_hash = ")
                        .push_bind(h.to_string())
                        .push(" ORDER BY height");
                },
            }
            q.push(" LIMIT 1");

            q.build_query_as::<(serde_json::Value,)>()
                .fetch_optional(pool)
                .await?
        });
        let Some((data,)) = row else {
            return Ok(None);
        };

        let leaf: LeafQueryData<SeqTypes> = serde_json::from_value(data)?;
        self.recency.touch(leaf.height() as i64);
        Ok(Some(leaf))
    }

    async fn get_leaves_in_range(
        &self,
        start_height: u32,
        end_height: u32,
    ) -> Result<Vec<LeafQueryData<SeqTypes>>> {
        with_pool!(&self.pool, |pool| {
            query_as::<_, (i64, serde_json::Value)>(
                "SELECT height, data FROM leaf WHERE height >= $1 AND height < $2 ORDER BY height",
            )
            .bind(start_height as i64)
            .bind(end_height as i64)
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|(height, data)| {
                let leaf = serde_json::from_value(data)?;
                self.recency.touch(height);
                Ok(leaf)
            })
            .collect::<Result<Vec<_>, serde_json::Error>>()
            .map_err(anyhow::Error::new)
        })
    }

    async fn insert_leaf(&self, leaf: LeafQueryData<SeqTypes>) -> Result<()> {
        let height = leaf.height() as i64;
        let hash = leaf.hash().to_string();
        let block_hash = leaf.block_hash().to_string();
        let payload_hash = leaf.payload_hash().to_string();
        let data = serde_json::to_value(&leaf)?;

        // Compute both values before the retry loop so retries reuse them (idempotent).
        let pending = self.recency.drain();
        let insert_tick = self.recency.next_tick.fetch_add(1, Ordering::Relaxed);

        let result = WRITE_BACKOFF
            .retry_if(
                WRITE_RETRY_MAX,
                |_| true,
                || async {
                    with_pool!(&self.pool, |pool| {
                        let mut tx = pool.begin().await?;

                        tracing::debug!(height, hash, "inserting leaf");
                        query(
                            "INSERT INTO leaf (height, hash, block_hash, payload_hash, data, \
                             last_used) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (height) DO \
                             UPDATE SET data = excluded.data, last_used = excluded.last_used",
                        )
                        .bind(height)
                        .bind(&hash)
                        .bind(&block_hash)
                        .bind(&payload_hash)
                        .bind(&data)
                        .bind(insert_tick)
                        .execute(tx.as_mut())
                        .await
                        .context("inserting new leaf")?;
                        tracing::debug!(height, hash, "inserted leaf");

                        // Flush pending recency touches accumulated since the last insert.
                        for (h, tick) in &pending {
                            query("UPDATE leaf SET last_used = $1 WHERE height = $2")
                                .bind(tick)
                                .bind(h)
                                .execute(tx.as_mut())
                                .await
                                .context("flushing recency touch")?;
                        }

                        // GC: evict least-recently-used leaves until count <= num_leaves.
                        let (num_leaves,): (i64,) = query_as("SELECT count(*) FROM leaf")
                            .fetch_one(tx.as_mut())
                            .await
                            .context("counting leaves")?;
                        let to_delete = num_leaves.saturating_sub(i64::from(self.num_leaves));
                        if to_delete > 0 {
                            tracing::debug!("garbage collecting {to_delete} leaves");
                            let res = query(
                                "DELETE FROM leaf WHERE height IN (SELECT height FROM leaf ORDER \
                                 BY last_used ASC, height ASC LIMIT $1)",
                            )
                            .bind(to_delete)
                            .execute(tx.as_mut())
                            .await
                            .context("deleting old leaves")?;
                            tracing::debug!("deleted {} leaves", res.rows_affected());
                        }

                        tx.commit().await?;
                        Ok(())
                    })
                },
            )
            .await;

        if result.is_err() {
            // Restore drained touches so a recently-read leaf is not wrongly evicted later.
            // Use `or_insert` so any newer touch already recorded for that height wins.
            let mut dirty = self.recency.dirty.lock().unwrap();
            for (h, tick) in pending {
                dirty.entry(h).or_insert(tick);
            }
        }

        result
    }

    async fn stake_table_lower_bound(
        &self,
        epoch: EpochNumber,
    ) -> Result<Option<(EpochNumber, StakeTableState, Version, Version)>> {
        with_pool!(&self.pool, |pool| {
            let mut tx = pool.begin().await?;

            // The largest epoch number the database can represent is `i64::MAX`. Since we are only
            // looking for a lower bound, if requested for an epoch number that can overflow, we can
            // simply return the lower bound of `i64::MAX`.
            let epoch = min(*epoch, i64::MAX as u64) as i64;

            let Some((epoch, epoch_root_protocol_version, next_epoch_root_protocol_version)) =
                query_as::<_, (i64, String, String)>(
                    "SELECT epoch, epoch_root_protocol_version, next_epoch_root_protocol_version \
                     FROM stake_table_epoch WHERE epoch <= $1 ORDER BY epoch DESC LIMIT 1",
                )
                .bind(epoch)
                .fetch_optional(tx.as_mut())
                .await
                .context("loading epoch lower bound")?
            else {
                return Ok(None);
            };
            let epoch_root_protocol_version = versions::parse_version(&epoch_root_protocol_version)
                .with_context(|| {
                    format!(
                        "parsing stored epoch root protocol version \
                         {epoch_root_protocol_version:?} for epoch {epoch}"
                    )
                })?;
            let next_epoch_root_protocol_version =
                versions::parse_version(&next_epoch_root_protocol_version).with_context(|| {
                    format!(
                        "parsing stored next epoch root protocol version \
                         {next_epoch_root_protocol_version:?} for epoch {epoch}"
                    )
                })?;

            let validators = query_as::<_, (Value,)>(
                "SELECT data FROM stake_table_validator WHERE epoch = $1 ORDER BY idx",
            )
            .bind(epoch)
            .fetch(tx.as_mut())
            .map_err(anyhow::Error::new)
            .and_then(|(json,)| async move {
                let validator: RegisteredValidator<BLSPubKey> = serde_json::from_value(json)?;
                Ok((validator.account, validator))
            })
            .try_collect()
            .await
            .context(format!("loading stake table for epoch {epoch}"))?;

            let validator_exits =
                query_as::<_, (String,)>("SELECT address FROM stake_table_exit WHERE epoch <= $1")
                    .bind(epoch)
                    .fetch(tx.as_mut())
                    .map_err(anyhow::Error::new)
                    .and_then(|(s,)| async move { Ok(Address::from_str(&s)?) })
                    .try_collect()
                    .await
                    .context(format!("loading validator exits for epoch {epoch}"))?;

            let used_bls_keys =
                query_as::<_, (String,)>("SELECT key FROM stake_table_bls_key WHERE epoch <= $1")
                    .bind(epoch)
                    .fetch(tx.as_mut())
                    .map_err(anyhow::Error::new)
                    .and_then(|(s,)| async move { Ok(BLSPubKey::from_str(&s)?) })
                    .try_collect()
                    .await
                    .context(format!("loading BLS keys for epoch {epoch}"))?;

            let used_schnorr_keys = query_as::<_, (String,)>(
                "SELECT key FROM stake_table_schnorr_key WHERE epoch <= $1",
            )
            .bind(epoch)
            .fetch(tx.as_mut())
            .map_err(anyhow::Error::new)
            .and_then(|(s,)| async move { Ok(StateVerKey::from_str(&s)?) })
            .try_collect()
            .await
            .context(format!("loading Schnorr keys for epoch {epoch}"))?;

            let used_x25519_keys = query_as::<_, (String,)>(
                "SELECT key FROM stake_table_x25519_key WHERE epoch <= $1",
            )
            .bind(epoch)
            .fetch(tx.as_mut())
            .map_err(anyhow::Error::new)
            .and_then(|(s,)| async move { Ok(x25519::PublicKey::from_str(&s)?) })
            .try_collect()
            .await
            .context(format!("loading x25519 keys for epoch {epoch}"))?;

            let used_slh_dsa_keys = query_as::<_, (String,)>(
                "SELECT key FROM stake_table_slh_dsa_key WHERE epoch <= $1",
            )
            .bind(epoch)
            .fetch(tx.as_mut())
            .map_err(anyhow::Error::new)
            .and_then(
                |(s,)| async move { Ok(SlhDsaKeyBytes::from(hex::decode_to_array::<_, 32>(s)?)) },
            )
            .try_collect()
            .await
            .context(format!("loading SLH-DSA keys for epoch {epoch}"))?;

            Ok(Some((
                EpochNumber::new(epoch as u64),
                StakeTableState::new(
                    validators,
                    validator_exits,
                    used_bls_keys,
                    used_schnorr_keys,
                    used_x25519_keys,
                    used_slh_dsa_keys,
                ),
                // No used Ed448 keys: `insert_stake_table` refuses a state that has any.
                epoch_root_protocol_version,
                next_epoch_root_protocol_version,
            )))
        })
    }

    async fn insert_stake_table(
        &self,
        epoch: EpochNumber,
        stake_table: &StakeTableState,
        epoch_root_protocol_version: Version,
        next_epoch_root_protocol_version: Version,
    ) -> Result<()> {
        // The used Ed448 keys have no table yet, and storing the state without them would change
        // its hash when it is loaded again.
        anyhow::ensure!(
            stake_table.used_ed448_keys().is_empty(),
            "storing the used Ed448 keys of a stake table is not supported yet"
        );
        let epoch = i64::try_from(*epoch).context("epoch overflow")?;
        let epoch_root_protocol_version_str = epoch_root_protocol_version.to_string();
        let next_epoch_root_protocol_version_str = next_epoch_root_protocol_version.to_string();
        let validators = stake_table
            .validators()
            .values()
            .cloned()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;

        WRITE_BACKOFF
            .retry_if(
                WRITE_RETRY_MAX,
                |_| true,
                || async {
                    with_pool!(&self.pool, |pool| {
                        let mut tx = pool.begin().await?;

                        // Record that the stake table for this epoch is available, along with the
                        // versions of the epoch root headers in epochs `e-2` and `e-1` (snapshot points
                        // for `e` and `e+1`). The stake table for an epoch is immutable, so if the row
                        // already exists (e.g. a concurrent or repeated catchup) the whole operation is
                        // a no-op: skip the remaining inserts to avoid spurious UNIQUE-constraint
                        // retries.
                        let inserted = query(
                            "INSERT INTO stake_table_epoch (epoch, epoch_root_protocol_version, \
                             next_epoch_root_protocol_version) VALUES ($1, $2, $3) ON CONFLICT \
                             (epoch) DO NOTHING",
                        )
                        .bind(epoch)
                        .bind(&epoch_root_protocol_version_str)
                        .bind(&next_epoch_root_protocol_version_str)
                        .execute(tx.as_mut())
                        .await
                        .context(format!(
                            "recording stake table availability for epoch {epoch}"
                        ))?;
                        if inserted.rows_affected() == 0 {
                            return Ok(());
                        }

                        QueryBuilder::new("INSERT INTO stake_table_validator (epoch, idx, data) ")
                            .push_values(validators.iter().enumerate(), |mut q, (i, data)| {
                                q.push_bind(epoch).push_bind(i as i64).push_bind(data);
                            })
                            .build()
                            .execute(tx.as_mut())
                            .await
                            .context(format!("inserting validators for epoch {epoch}"))?;

                        // Insert only newly used BLS keys. There are none on a chain whose
                        // validators all registered without one, and an `INSERT` of no rows is
                        // not valid SQL.
                        if !stake_table.used_bls_keys().is_empty() {
                            QueryBuilder::new("INSERT INTO stake_table_bls_key (epoch, key) ")
                                .push_values(stake_table.used_bls_keys(), |mut q, key| {
                                    q.push_bind(epoch).push_bind(key.to_string());
                                })
                                // If we insert keys out of order, make sure `epoch` reflects the earliest
                                // time when this key was added to the state.
                                .push(
                                    " ON CONFLICT (key) DO UPDATE SET epoch = excluded.epoch \
                                     WHERE excluded.epoch < stake_table_bls_key.epoch",
                                )
                                .build()
                                .execute(tx.as_mut())
                                .await
                                .context(format!(
                                    "inserting newly used BLS keys for epoch {epoch}"
                                ))?;
                        }

                        // Insert only newly used Schnorr keys.
                        if !stake_table.used_schnorr_keys().is_empty() {
                            QueryBuilder::new("INSERT INTO stake_table_schnorr_key (epoch, key) ")
                                .push_values(stake_table.used_schnorr_keys(), |mut q, key| {
                                    q.push_bind(epoch).push_bind(key.to_string());
                                })
                                // If we insert keys out of order, make sure `epoch` reflects the earliest
                                // time when this key was added to the state.
                                .push(
                                    " ON CONFLICT (key) DO UPDATE SET epoch = excluded.epoch \
                                     WHERE excluded.epoch < stake_table_schnorr_key.epoch",
                                )
                                .build()
                                .execute(tx.as_mut())
                                .await
                                .context(format!(
                                    "inserting newly used Schnorr keys for epoch {epoch}"
                                ))?;
                        }

                        // Insert only newly used x25519 keys.
                        if !stake_table.used_x25519_keys().is_empty() {
                            QueryBuilder::new("INSERT INTO stake_table_x25519_key (epoch, key) ")
                                .push_values(stake_table.used_x25519_keys(), |mut q, key| {
                                    q.push_bind(epoch).push_bind(key.to_string());
                                })
                                // If we insert keys out of order, make sure `epoch` reflects the earliest
                                // time when this key was added to the state.
                                .push(
                                    " ON CONFLICT (key) DO UPDATE SET epoch = excluded.epoch \
                                     WHERE excluded.epoch < stake_table_x25519_key.epoch",
                                )
                                .build()
                                .execute(tx.as_mut())
                                .await
                                .context(format!(
                                    "inserting newly used x25519 keys for epoch {epoch}"
                                ))?;
                        }

                        // Insert only newly used SLH-DSA keys.
                        if !stake_table.used_slh_dsa_keys().is_empty() {
                            QueryBuilder::new("INSERT INTO stake_table_slh_dsa_key (epoch, key) ")
                                .push_values(stake_table.used_slh_dsa_keys(), |mut q, key| {
                                    q.push_bind(epoch)
                                        .push_bind(hex::encode_prefixed(key.as_slice()));
                                })
                                // If we insert keys out of order, make sure `epoch` reflects the earliest
                                // time when this key was added to the state.
                                .push(
                                    " ON CONFLICT (key) DO UPDATE SET epoch = excluded.epoch \
                                     WHERE excluded.epoch < stake_table_slh_dsa_key.epoch",
                                )
                                .build()
                                .execute(tx.as_mut())
                                .await
                                .context(format!(
                                    "inserting newly used SLH-DSA keys for epoch {epoch}"
                                ))?;
                        }

                        // Insert only the new validator exits.
                        if !stake_table.validator_exits().is_empty() {
                            QueryBuilder::new("INSERT INTO stake_table_exit (epoch, address) ")
                                .push_values(stake_table.validator_exits(), |mut q, address| {
                                    q.push_bind(epoch).push_bind(address.to_string());
                                })
                                // If we insert exits out of order, make sure `epoch` reflects the earliest
                                // time when this exit was added to the state.
                                .push(
                                    " ON CONFLICT (address) DO UPDATE SET epoch = excluded.epoch \
                                     WHERE excluded.epoch < stake_table_exit.epoch",
                                )
                                .build()
                                .execute(tx.as_mut())
                                .await
                                .context(format!(
                                    "inserting new validator exits for epoch {epoch}"
                                ))?;
                        }

                        tx.commit().await?;
                        Ok(())
                    })
                },
            )
            .await
    }
}

#[cfg(test)]
mod test {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use hotshot_query_service::data_source::storage::sql::testing::TmpPostgres;
    use pretty_assertions::assert_eq;
    use sqlx::sqlite::SqliteConnectOptions;
    use tempfile::tempdir;
    use versions::{EPOCH_VERSION, NEW_PROTOCOL_VERSION};

    use super::*;
    use crate::testing::{leaf_chain, random_validator};

    #[derive(Clone, Copy, Debug)]
    enum Backend {
        Sqlite,
        Postgres,
    }

    impl Backend {
        async fn temp_db(self) -> TestDb {
            match self {
                Self::Sqlite => TestDb::Sqlite(tempdir().unwrap()),
                Self::Postgres => TestDb::Postgres(TmpPostgres::init().await),
            }
        }

        /// Hold the returned [`TestDb`] for the whole test, since dropping it deletes the
        /// database.
        async fn open(self, num_leaves: u32) -> (SqlStorage, TestDb) {
            let tmp = self.temp_db().await;
            (tmp.connect(num_leaves).await, tmp)
        }
    }

    /// A database that outlives the [`SqlStorage`] handles connected to it, so a test can drop a
    /// handle and reconnect as a restarted node would.
    enum TestDb {
        Sqlite(tempfile::TempDir),
        Postgres(TmpPostgres),
    }

    impl TestDb {
        async fn connect(&self, num_leaves: u32) -> SqlStorage {
            match self {
                Self::Sqlite(dir) => LightClientSqliteOptions {
                    lc_path: Some(dir.path().join("lc.db")),
                    num_leaves,
                    ..Default::default()
                }
                .connect()
                .await
                .unwrap(),
                Self::Postgres(tmp) => LightClientPostgresOptions {
                    connect: PgConnectOptions::new()
                        .host(&tmp.host())
                        .port(tmp.port())
                        .username("postgres")
                        .password("password"),
                    num_connections: 5,
                    num_leaves,
                }
                .connect()
                .await
                .unwrap(),
            }
        }
    }

    #[rstest_reuse::template]
    #[rstest::rstest]
    #[case::sqlite(Backend::Sqlite)]
    #[case::postgres(Backend::Postgres)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn backends(#[case] backend: Backend) {}

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_survives_reconnect(#[case] backend: Backend) {
        let tmp = backend.temp_db().await;
        let leaf = leaf_chain(0..1, EPOCH_VERSION).await.remove(0);
        let state = random_stake_table();
        {
            let db = tmp.connect(10).await;
            db.insert_leaf(leaf.clone()).await.unwrap();
            db.insert_stake_table(EpochNumber::new(3), &state, EPOCH_VERSION, EPOCH_VERSION)
                .await
                .unwrap();
        }

        let db = tmp.connect(10).await;
        assert_eq!(
            db.leaf_upper_bound(LeafId::Number(0)).await.unwrap(),
            Some(leaf)
        );
        assert_eq!(
            db.stake_table_lower_bound(EpochNumber::new(5))
                .await
                .unwrap()
                .unwrap(),
            (EpochNumber::new(3), state, EPOCH_VERSION, EPOCH_VERSION)
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_default_storage_survives_connection_churn() {
        let db = SqlStorage::default().await.unwrap();

        {
            let DbPool::Sqlite(pool) = &db.pool else {
                unreachable!("default storage is SQLite");
            };
            let conn = pool.acquire().await.unwrap();
            drop(conn);
        }

        let leaf = leaf_chain(0..1, EPOCH_VERSION).await.remove(0);
        db.insert_leaf(leaf).await.unwrap();
        assert_eq!(db.block_height().await.unwrap(), 1);
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_default_storage_survives_idle_reap() {
        use std::time::Duration;

        let db = SqlStorage::default().await.unwrap();
        let path = db
            ._tmp
            .as_ref()
            .expect("default storage must own a tempdir")
            .path()
            .join("lc.db");

        let opt = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(false);
        let pool = SqlitePoolOptions::default()
            .max_connections(5)
            .min_connections(0)
            .idle_timeout(Some(Duration::from_millis(50)))
            .connect_with(opt)
            .await
            .unwrap();

        let (height,): (i64,) = sqlx::query_as("SELECT COALESCE(max(height) + 1, 0) FROM leaf")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(height, 0);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pool.size() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(pool.size(), 0, "pool did not reap idle connections in time");

        let (height,): (i64,) = sqlx::query_as("SELECT COALESCE(max(height) + 1, 0) FROM leaf")
            .fetch_one(&pool)
            .await
            .expect("schema must survive the pool reaping idle connections");
        assert_eq!(height, 0);

        drop(db);
    }

    // Regression: `leaf_upper_bound` previously did a SELECT then an UPDATE
    // (LRU recency bump) inside one write transaction, so every read took the
    // WAL write lock and contended with concurrent inserts under a full-history
    // backfill, producing SQLITE_BUSY. The read path is now a pure SELECT.
    // The cache is smaller than the chain, so on Postgres concurrent inserts also
    // race their recency updates against each other's eviction, which can deadlock
    // and must be absorbed by the write retries.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_concurrent_reads_do_not_lock(#[case] backend: Backend) {
        let (db, _tmp) = backend.open(8).await;
        let db = Arc::new(db);
        let leaves = leaf_chain(0..40, EPOCH_VERSION).await;

        let mut tasks = Vec::new();
        for leaf in leaves {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                db.insert_leaf(leaf).await.map(|_| ())
            }));
        }
        for h in 0..40usize {
            let read_db = db.clone();
            tasks.push(tokio::spawn(async move {
                read_db
                    .leaf_upper_bound(LeafId::Number(h))
                    .await
                    .map(|_| ())
            }));
            let height_db = db.clone();
            tasks.push(tokio::spawn(async move {
                height_db.block_height().await.map(|_| ())
            }));
        }

        for task in tasks {
            task.await
                .unwrap()
                .expect("concurrent op must not fail with a database lock error");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[test_log::test]
    async fn test_default_storage_tempdir_is_owner_only() {
        let db = SqlStorage::default().await.unwrap();
        let dir = db
            ._tmp
            .as_ref()
            .expect("default storage must own a tempdir");
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "tempdir must be owner-only, got {mode:o}");
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_file_backed_creates_parent_dir() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("subdir").join("lc.db");
        let db = LightClientSqliteOptions {
            lc_path: Some(path.clone()),
            ..Default::default()
        }
        .connect()
        .await
        .unwrap();
        assert_eq!(db.block_height().await.unwrap(), 0);
        assert!(path.exists(), "sqlite file should have been created");
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_block_height(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        // Test with empty db.
        assert_eq!(db.block_height().await.unwrap(), 0);

        // Test with nonconsecutive leaves.
        let leaf = leaf_chain(100..101, EPOCH_VERSION).await.remove(0);
        db.insert_leaf(leaf).await.unwrap();
        assert_eq!(db.block_height().await.unwrap(), 101);
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_leaf_upper_bound_exact(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let leaf = leaf_chain(0..1, EPOCH_VERSION).await.remove(0);
        db.insert_leaf(leaf.clone()).await.unwrap();
        assert_eq!(
            db.leaf_upper_bound(LeafId::Number(0))
                .await
                .unwrap()
                .unwrap(),
            leaf
        );
        assert_eq!(
            db.leaf_upper_bound(LeafId::Hash(leaf.hash()))
                .await
                .unwrap()
                .unwrap(),
            leaf
        );
        assert_eq!(
            db.leaf_upper_bound(BlockId::Number(0))
                .await
                .unwrap()
                .unwrap(),
            leaf
        );
        assert_eq!(
            db.leaf_upper_bound(BlockId::Hash(leaf.block_hash()))
                .await
                .unwrap()
                .unwrap(),
            leaf
        );
        assert_eq!(
            db.leaf_upper_bound(BlockId::PayloadHash(leaf.payload_hash()))
                .await
                .unwrap()
                .unwrap()
                .payload_hash(),
            leaf.payload_hash()
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_leaf_upper_bound_loose(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let leaves = leaf_chain(0..=1, EPOCH_VERSION).await;
        db.insert_leaf(leaves[1].clone()).await.unwrap();
        assert_eq!(
            db.leaf_upper_bound(LeafId::Number(0))
                .await
                .unwrap()
                .unwrap(),
            leaves[1]
        );
        // Searching by hash either gives an exact match or fails, there is no way of "upper
        // bounding" a hash.
        assert_eq!(
            db.leaf_upper_bound(LeafId::Hash(leaves[0].hash()))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            db.leaf_upper_bound(BlockId::Hash(leaves[0].block_hash()))
                .await
                .unwrap(),
            None
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_leaf_upper_bound_least_upper_bound(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let leaves = leaf_chain(0..=2, EPOCH_VERSION).await;
        db.insert_leaf(leaves[2].clone()).await.unwrap();
        db.insert_leaf(leaves[1].clone()).await.unwrap();
        assert_eq!(
            db.leaf_upper_bound(LeafId::Number(0))
                .await
                .unwrap()
                .unwrap(),
            leaves[1]
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_leaf_upper_bound_not_found(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let leaves = leaf_chain(0..=1, EPOCH_VERSION).await;
        db.insert_leaf(leaves[0].clone()).await.unwrap();
        assert_eq!(db.leaf_upper_bound(LeafId::Number(1)).await.unwrap(), None);
        assert_eq!(
            db.leaf_upper_bound(LeafId::Hash(leaves[1].hash()))
                .await
                .unwrap(),
            None
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_gc_last_inserted(#[case] backend: Backend) {
        let (db, _guard) = backend.open(1).await;

        let leaves = leaf_chain(0..=1, EPOCH_VERSION).await;
        db.insert_leaf(leaves[1].clone()).await.unwrap();
        db.insert_leaf(leaves[0].clone()).await.unwrap();

        assert_eq!(
            db.leaf_upper_bound(LeafId::Number(0))
                .await
                .unwrap()
                .unwrap(),
            leaves[0]
        );
        assert_eq!(db.leaf_upper_bound(LeafId::Number(1)).await.unwrap(), None);
    }

    // LRU GC: leaf touched by a read is kept; untouched leaf is evicted.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_gc_evicts_least_recently_used(#[case] backend: Backend) {
        let (db, _guard) = backend.open(2).await;

        let leaves = leaf_chain(0..=2, EPOCH_VERSION).await;
        db.insert_leaf(leaves[0].clone()).await.unwrap();
        db.insert_leaf(leaves[1].clone()).await.unwrap();

        // Touch leaf 0 via a read, making leaf 1 the least-recently-used.
        db.leaf_upper_bound(LeafId::Number(0)).await.unwrap();

        // Insert leaf 2; GC evicts 1 (LRU) to bring count back to 2.
        db.insert_leaf(leaves[2].clone()).await.unwrap();

        // Check exact presence/absence via hash lookups (the Number variant is an
        // upper bound, so it would return a higher leaf instead of None).
        assert_eq!(
            db.leaf_upper_bound(LeafId::Hash(leaves[0].hash()))
                .await
                .unwrap(),
            Some(leaves[0].clone()),
            "leaf 0 was recently read and must be kept"
        );
        assert_eq!(
            db.leaf_upper_bound(LeafId::Hash(leaves[1].hash()))
                .await
                .unwrap(),
            None,
            "leaf 1 was least-recently-used and must be evicted"
        );
        assert_eq!(
            db.leaf_upper_bound(LeafId::Hash(leaves[2].hash()))
                .await
                .unwrap(),
            Some(leaves[2].clone()),
            "leaf 2 was just inserted and must be kept"
        );
    }

    // Recency (last_used) must survive a process restart so GC after reopen
    // still honours access history. Specifically: `next_tick` must be seeded
    // above the persisted MAX(last_used) so that a touch recorded after reopen
    // outranks all pre-restart last_used values.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_recency_survives_restart(#[case] backend: Backend) {
        let tmp = backend.temp_db().await;
        let leaves = leaf_chain(0..=3, EPOCH_VERSION).await;

        {
            let db = tmp.connect(2).await;
            db.insert_leaf(leaves[0].clone()).await.unwrap();
            db.insert_leaf(leaves[1].clone()).await.unwrap();

            // Touch leaf 0 so it has a higher last_used than leaf 1.
            db.leaf_upper_bound(LeafId::Number(0)).await.unwrap();

            // Insert leaf 2; GC evicts leaf 1 (LRU); flushes the touch for leaf 0.
            // After GC: {leaf 0, leaf 2} remain.
            db.insert_leaf(leaves[2].clone()).await.unwrap();
        }

        // Reopen. next_tick seeds from MAX(last_used) + 1, so any post-reopen
        // tick is strictly greater than all persisted last_used values.
        {
            let db = tmp.connect(2).await;

            // Touch leaf 2 after reopen; its tick now exceeds all pre-restart last_used.
            db.leaf_upper_bound(LeafId::Hash(leaves[2].hash()))
                .await
                .unwrap();

            // Insert leaf 3; GC evicts the leaf with the lowest last_used (leaf 0,
            // whose pre-restart tick is lower than leaf 2's post-reopen tick).
            // After GC: {leaf 2, leaf 3} remain.
            db.insert_leaf(leaves[3].clone()).await.unwrap();

            assert_eq!(
                db.leaf_upper_bound(LeafId::Hash(leaves[0].hash()))
                    .await
                    .unwrap(),
                None,
                "leaf 0 had the lowest persisted last_used and must be evicted"
            );
            assert_eq!(
                db.leaf_upper_bound(LeafId::Hash(leaves[2].hash()))
                    .await
                    .unwrap(),
                Some(leaves[2].clone()),
                "leaf 2 was touched after reopen and must survive"
            );
            assert_eq!(
                db.leaf_upper_bound(LeafId::Hash(leaves[3].hash()))
                    .await
                    .unwrap(),
                Some(leaves[3].clone()),
                "leaf 3 was just inserted and must survive"
            );
        }
    }

    // The shutdown flush must persist read-path touches when no insert follows the
    // final reads, so GC after restart honours them. `Drop` spawns the flush as a
    // detached task inside a runtime, so the test awaits the same flush directly to
    // stay deterministic; the subsequent drop is then a no-op.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_recency_flushed_on_shutdown_without_insert(#[case] backend: Backend) {
        let tmp = backend.temp_db().await;
        let leaves = leaf_chain(0..=2, EPOCH_VERSION).await;

        {
            let db = tmp.connect(2).await;
            db.insert_leaf(leaves[0].clone()).await.unwrap();
            db.insert_leaf(leaves[1].clone()).await.unwrap();

            // Touch leaf 0 via a read; recorded only in memory.
            db.leaf_upper_bound(LeafId::Number(0)).await.unwrap();

            // No insert follows; run the shutdown flush explicitly and await it.
            Recency::flush(db.pool.clone(), db.recency.drain()).await;
        }

        // Reopen and insert leaf 2; GC evicts the lowest last_used. With the touch
        // flushed, leaf 0 outranks leaf 1, so leaf 1 is evicted.
        {
            let db = tmp.connect(2).await;
            db.insert_leaf(leaves[2].clone()).await.unwrap();

            assert_eq!(
                db.leaf_upper_bound(LeafId::Hash(leaves[0].hash()))
                    .await
                    .unwrap(),
                Some(leaves[0].clone()),
                "leaf 0 was touched before the shutdown flush and must survive"
            );
            assert_eq!(
                db.leaf_upper_bound(LeafId::Hash(leaves[1].hash()))
                    .await
                    .unwrap(),
                None,
                "leaf 1 was least-recently-used and must be evicted"
            );
        }
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_get_leaves_in_range(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let leaves = leaf_chain(0..5, EPOCH_VERSION).await;
        for leaf in &leaves {
            db.insert_leaf(leaf.clone()).await.unwrap();
        }

        let fetched = db.get_leaves_in_range(1, 4).await.unwrap();
        assert_eq!(fetched, leaves[1..4]);
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_get_leaves_in_range_not_found(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let leaves = leaf_chain(0..3, EPOCH_VERSION).await;
        for leaf in &leaves {
            db.insert_leaf(leaf.clone()).await.unwrap();
        }

        let fetched = db.get_leaves_in_range(3, 5).await.unwrap();
        assert!(fetched.is_empty());
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_insert_stake_table_idempotent(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let epoch = EpochNumber::new(1);
        let state = random_stake_table();
        db.insert_stake_table(epoch, &state, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        // Re-recording the same epoch is a no-op rather than a UNIQUE-constraint failure.
        db.insert_stake_table(epoch, &state, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        assert_eq!(
            db.stake_table_lower_bound(epoch).await.unwrap().unwrap(),
            (epoch, state, EPOCH_VERSION, EPOCH_VERSION)
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_lower_bound_exact(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let epoch = EpochNumber::new(1);
        let state = random_stake_table();
        db.insert_stake_table(epoch, &state, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        assert_eq!(
            db.stake_table_lower_bound(epoch).await.unwrap().unwrap(),
            (epoch, state, EPOCH_VERSION, EPOCH_VERSION)
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_lower_bound_loose(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let epoch = EpochNumber::new(1);
        let state = random_stake_table();
        db.insert_stake_table(epoch, &state, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        assert_eq!(
            db.stake_table_lower_bound(epoch + 1)
                .await
                .unwrap()
                .unwrap(),
            (epoch, state, EPOCH_VERSION, EPOCH_VERSION)
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_lower_bound_greatest_lower_bound(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let state1 = random_stake_table();
        let state2 = chain_stake_table(&state1);
        db.insert_stake_table(EpochNumber::new(1), &state1, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        db.insert_stake_table(EpochNumber::new(2), &state2, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();

        assert_eq!(
            db.stake_table_lower_bound(EpochNumber::new(3))
                .await
                .unwrap()
                .unwrap(),
            (EpochNumber::new(2), state2, EPOCH_VERSION, EPOCH_VERSION)
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_lower_bound_not_found(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;
        db.insert_stake_table(
            EpochNumber::new(2),
            &random_stake_table(),
            EPOCH_VERSION,
            EPOCH_VERSION,
        )
        .await
        .unwrap();
        assert_eq!(
            db.stake_table_lower_bound(EpochNumber::new(1))
                .await
                .unwrap(),
            None
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_keeps_every_epoch(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let mut states = Vec::from([random_stake_table()]);
        for _ in 1..150 {
            states.push(chain_stake_table(states.last().unwrap()));
        }
        for (epoch, state) in (1..).zip(&states) {
            db.insert_stake_table(EpochNumber::new(epoch), state, EPOCH_VERSION, EPOCH_VERSION)
                .await
                .unwrap();
        }

        for (epoch, state) in (1..).zip(states) {
            assert_eq!(
                db.stake_table_lower_bound(EpochNumber::new(epoch))
                    .await
                    .unwrap()
                    .unwrap(),
                (EpochNumber::new(epoch), state, EPOCH_VERSION, EPOCH_VERSION)
            );
        }
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_insert_out_of_order(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let state1 = random_stake_table();
        let state2 = chain_stake_table(&state1);
        db.insert_stake_table(EpochNumber::new(2), &state2, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        db.insert_stake_table(EpochNumber::new(1), &state1, EPOCH_VERSION, EPOCH_VERSION)
            .await
            .unwrap();

        assert_eq!(
            db.stake_table_lower_bound(EpochNumber::new(1))
                .await
                .unwrap()
                .unwrap(),
            (EpochNumber::new(1), state1, EPOCH_VERSION, EPOCH_VERSION)
        );
        assert_eq!(
            db.stake_table_lower_bound(EpochNumber::new(2))
                .await
                .unwrap()
                .unwrap(),
            (EpochNumber::new(2), state2, EPOCH_VERSION, EPOCH_VERSION)
        );
    }

    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_epoch_root_protocol_version_roundtrip(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let epoch = EpochNumber::new(1);
        let state = random_stake_table();
        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, EPOCH_VERSION)
            .await
            .unwrap();
        let (loaded_epoch, loaded_state, loaded_version, loaded_next_version) =
            db.stake_table_lower_bound(epoch).await.unwrap().unwrap();
        assert_eq!(loaded_epoch, epoch);
        assert_eq!(loaded_state, state);
        assert_eq!(loaded_version, NEW_PROTOCOL_VERSION);
        assert_eq!(loaded_next_version, EPOCH_VERSION);
    }

    /// Regression: storage previously dropped `used_x25519_keys` on round trip,
    /// so a reloaded `StakeTableState::commit()` diverged from the proposer's
    /// hash once any V3 events had been applied.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_x25519_keys_round_trip(#[case] backend: Backend) {
        use committable::Committable;

        let (db, _guard) = backend.open(100).await;
        let epoch = EpochNumber::new(1);
        let state = random_stake_table();
        assert!(
            !state.used_x25519_keys().is_empty(),
            "random_stake_table must populate used_x25519_keys for this test to be meaningful"
        );

        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await
            .unwrap();
        let (_, loaded, ..) = db.stake_table_lower_bound(epoch).await.unwrap().unwrap();

        assert_eq!(loaded.used_x25519_keys(), state.used_x25519_keys());
        assert_eq!(loaded.commit(), state.commit());
    }

    /// A validator row is the JSON of its `RegisteredValidator`, with no column for a key. So a
    /// validator registered through `StakeTableV4`, which has an SLH-DSA key and no BLS key, is
    /// stored like any other.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_v4_validators_round_trip(#[case] backend: Backend) {
        use committable::Committable;

        let (db, _guard) = backend.open(100).await;
        let epoch = EpochNumber::new(1);

        let mut with_both_keys: RegisteredValidator<BLSPubKey> = random_validator().into();
        with_both_keys.slh_dsa_key = Some(rand::random::<[u8; 32]>().into());
        let mut without_bls_key: RegisteredValidator<BLSPubKey> = random_validator().into();
        without_bls_key.stake_table_key = None;
        without_bls_key.slh_dsa_key = Some(rand::random::<[u8; 32]>().into());
        let validators = [&with_both_keys, &without_bls_key];
        let state = StakeTableState::new(
            validators.map(|v| (v.account, v.clone())).into(),
            Default::default(),
            with_both_keys.stake_table_key.into_iter().collect(),
            validators
                .iter()
                .filter_map(|v| v.state_ver_key.clone())
                .collect(),
            Default::default(),
            validators.iter().filter_map(|v| v.slh_dsa_key).collect(),
        );

        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await
            .unwrap();
        let (_, loaded, ..) = db.stake_table_lower_bound(epoch).await.unwrap().unwrap();

        assert_eq!(
            loaded.validators().get(&with_both_keys.account),
            Some(&with_both_keys)
        );
        assert_eq!(
            loaded.validators().get(&without_bls_key.account),
            Some(&without_bls_key)
        );
        assert_eq!(loaded, state);
        assert_eq!(loaded.commit(), state.commit());
    }

    /// A chain whose validators all registered through `StakeTableV4` has no used BLS key, and
    /// storage once built an `INSERT` of no rows for an empty set of BLS or Schnorr keys.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_without_used_keys_round_trip(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;
        let epoch = EpochNumber::new(1);

        let mut validator: RegisteredValidator<BLSPubKey> = random_validator().into();
        validator.stake_table_key = None;
        let state = StakeTableState::new(
            [(validator.account, validator)].into(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        );

        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await
            .unwrap();
        let (_, loaded, ..) = db.stake_table_lower_bound(epoch).await.unwrap().unwrap();

        assert_eq!(loaded, state);
    }

    /// As for `used_x25519_keys`: a state loaded without its used SLH-DSA keys has another hash
    /// than the one the proposer committed to.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_slh_dsa_keys_round_trip(#[case] backend: Backend) {
        use committable::Committable;

        let (db, _guard) = backend.open(100).await;
        let epoch = EpochNumber::new(1);
        let state = random_stake_table();
        assert!(
            !state.used_slh_dsa_keys().is_empty(),
            "random_stake_table must populate used_slh_dsa_keys for this test to be meaningful"
        );

        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await
            .unwrap();
        let (_, loaded, ..) = db.stake_table_lower_bound(epoch).await.unwrap().unwrap();

        assert_eq!(loaded.used_slh_dsa_keys(), state.used_slh_dsa_keys());
        assert_eq!(loaded.commit(), state.commit());
    }

    /// As for the used SLH-DSA keys: the hash of a state includes its used Ed448 keys, so a
    /// state loaded without them has another hash than the one the proposer committed to.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_ed448_keys_round_trip(#[case] backend: Backend) {
        use committable::Committable;

        let (db, _guard) = backend.open(100).await;
        let epoch = EpochNumber::new(1);
        let state = random_stake_table().with_used_ed448_keys(
            [random_ed448_key(), random_ed448_key()]
                .into_iter()
                .collect(),
        );

        db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await
            .unwrap();
        let (_, loaded, ..) = db.stake_table_lower_bound(epoch).await.unwrap().unwrap();

        assert_eq!(loaded.used_ed448_keys(), state.used_ed448_keys());
        assert_eq!(loaded.commit(), state.commit());
        assert_eq!(loaded, state);
    }

    /// A restarted node loads its stake tables from the database. The used Ed448 keys must come
    /// back from there too, or the reloaded state has another hash than before the restart.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_ed448_keys_survive_restart(#[case] backend: Backend) {
        use committable::Committable;

        let tmp = backend.temp_db().await;
        let epoch = EpochNumber::new(1);
        let state = random_stake_table().with_used_ed448_keys(
            [random_ed448_key(), random_ed448_key()]
                .into_iter()
                .collect(),
        );
        {
            let db = tmp.connect(100).await;
            db.insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
                .await
                .unwrap();
        }

        let db = tmp.connect(100).await;
        let (loaded_epoch, loaded, ..) = db.stake_table_lower_bound(epoch).await.unwrap().unwrap();

        assert_eq!(loaded_epoch, epoch);
        assert_eq!(loaded.used_ed448_keys(), state.used_ed448_keys());
        assert_eq!(loaded.commit(), state.commit());
        assert_eq!(loaded, state);
    }

    /// A used Ed448 key belongs to the epoch where it is first used and to every later epoch,
    /// never to an earlier one. Stake tables may arrive out of order, so storing a later epoch
    /// first must not give its keys to an earlier epoch stored after it, and storing a later
    /// epoch last must not take a key away from the earlier epochs that already have it.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_ed448_key_keeps_its_first_epoch(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;

        let key_a = random_ed448_key();
        let key_b = random_ed448_key();
        let key_c = random_ed448_key();
        let without_ed448_keys_1 = random_stake_table();
        let without_ed448_keys_2 = chain_stake_table(&without_ed448_keys_1);
        let without_ed448_keys_3 = chain_stake_table(&without_ed448_keys_2);
        let state1 = without_ed448_keys_1.with_used_ed448_keys([key_a].into_iter().collect());
        let state2 =
            without_ed448_keys_2.with_used_ed448_keys([key_a, key_b].into_iter().collect());
        let state3 =
            without_ed448_keys_3.with_used_ed448_keys([key_a, key_b, key_c].into_iter().collect());

        for (epoch, state) in [(2, &state2), (1, &state1), (3, &state3)] {
            db.insert_stake_table(
                EpochNumber::new(epoch),
                state,
                NEW_PROTOCOL_VERSION,
                NEW_PROTOCOL_VERSION,
            )
            .await
            .unwrap();
        }

        for (epoch, state) in [(1, state1), (2, state2), (3, state3)] {
            let (loaded_epoch, loaded, ..) = db
                .stake_table_lower_bound(EpochNumber::new(epoch))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(loaded_epoch, EpochNumber::new(epoch));
            assert_eq!(
                loaded.used_ed448_keys(),
                state.used_ed448_keys(),
                "used Ed448 keys of epoch {epoch}"
            );
            assert_eq!(loaded, state, "stake table of epoch {epoch}");
        }
    }

    /// Storage has no place for the used Ed448 keys yet. A state stored without them would load
    /// with another hash than the one the proposer committed to, so it is refused instead.
    #[test_log::test(rstest_reuse::apply(backends))]
    async fn test_stake_table_with_ed448_keys_is_not_stored(#[case] backend: Backend) {
        let (db, _guard) = backend.open(100).await;
        let epoch = EpochNumber::new(1);
        let without_ed448_keys = random_stake_table();
        let ed448_key = hotshot_contract_adapter::stake_table::Ed448KeyBytes::from([7; 57]);
        let state = without_ed448_keys
            .clone()
            .with_used_ed448_keys([ed448_key].into_iter().collect());

        let result = db
            .insert_stake_table(epoch, &state, NEW_PROTOCOL_VERSION, NEW_PROTOCOL_VERSION)
            .await;

        assert!(
            result.is_err(),
            "a state with used Ed448 keys must not be stored"
        );
        assert_eq!(db.stake_table_lower_bound(epoch).await.unwrap(), None);

        // Nothing was left for the epoch: a state without Ed448 keys is stored as usual.
        db.insert_stake_table(
            epoch,
            &without_ed448_keys,
            NEW_PROTOCOL_VERSION,
            NEW_PROTOCOL_VERSION,
        )
        .await
        .unwrap();
        assert_eq!(
            db.stake_table_lower_bound(epoch).await.unwrap().unwrap(),
            (
                epoch,
                without_ed448_keys,
                NEW_PROTOCOL_VERSION,
                NEW_PROTOCOL_VERSION
            )
        );
    }

    /// Make a stake table state with all fields populated.
    fn random_stake_table() -> StakeTableState {
        let validator = random_validator();
        let mut candidate: RegisteredValidator<BLSPubKey> = validator.clone().into();
        let slh_dsa_key = SlhDsaKeyBytes::from(rand::random::<[u8; 32]>());
        candidate.slh_dsa_key = Some(slh_dsa_key);
        let x25519_key =
            x25519::PublicKey::try_from(rand::random::<[u8; 32]>().as_slice()).unwrap();
        let candidate_bls = candidate
            .stake_table_key
            .expect("random_validator returns authenticated validator");
        StakeTableState::new(
            [(candidate.account, candidate.clone())]
                .into_iter()
                .collect(),
            [Address::random()].into_iter().collect(),
            [candidate_bls].into_iter().collect(),
            [candidate
                .state_ver_key
                .expect("random_validator has valid schnorr key")]
            .into_iter()
            .collect(),
            [x25519_key].into_iter().collect(),
            [slh_dsa_key].into_iter().collect(),
        )
    }

    /// Create a new stake table state which is a possible successor to the given state.
    fn chain_stake_table(state: &StakeTableState) -> StakeTableState {
        let new_validator = random_validator();
        let mut new_candidate: RegisteredValidator<BLSPubKey> = new_validator.clone().into();
        let new_slh_dsa_key = SlhDsaKeyBytes::from(rand::random::<[u8; 32]>());
        new_candidate.slh_dsa_key = Some(new_slh_dsa_key);
        let new_candidate_bls = new_candidate
            .stake_table_key
            .expect("random_validator returns authenticated validator");
        let new_exit = Address::random();
        let new_x25519 =
            x25519::PublicKey::try_from(rand::random::<[u8; 32]>().as_slice()).unwrap();
        StakeTableState::new(
            state
                .validators()
                .values()
                .chain([&new_candidate])
                .map(|v| (v.account, v.clone()))
                .collect(),
            state
                .validator_exits()
                .iter()
                .chain([&new_exit])
                .cloned()
                .collect(),
            state
                .used_bls_keys()
                .iter()
                .chain([&new_candidate_bls])
                .cloned()
                .collect(),
            state
                .used_schnorr_keys()
                .iter()
                .chain([new_candidate
                    .state_ver_key
                    .as_ref()
                    .expect("random_validator has valid schnorr key")])
                .cloned()
                .collect(),
            state
                .used_x25519_keys()
                .iter()
                .chain([&new_x25519])
                .cloned()
                .collect(),
            state
                .used_slh_dsa_keys()
                .iter()
                .chain([&new_slh_dsa_key])
                .cloned()
                .collect(),
        )
    }

    /// A random value for a used Ed448 key.
    fn random_ed448_key() -> hotshot_contract_adapter::stake_table::Ed448KeyBytes {
        let bytes: [u8; 57] = std::array::from_fn(|_| rand::random());
        bytes.into()
    }
}
