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

//! SQL transactions
//!
//! A transaction encapsulates all the mutable functionality provided by the SQL database, and
//! allows for mutable operations to be combined into complex updates that affect the main database
//! atomically. A transaction also provides all the immutable query functionality of a regular
//! database connection, so that the updated state of the database can be queried midway through a
//! transaction.

use std::{
    fmt::{Debug, Display},
    marker::PhantomData,
    time::Instant,
};

use anyhow::{Context, bail};
use async_trait::async_trait;
use committable::Committable;
use derive_more::{Deref, DerefMut};
use futures::future::Future;
use hotshot_metrics::{Counter, Gauge, Histogram, Metrics};
use hotshot_types::{
    data::{VidShare, digest_form::HasDigestForm, strip::StripSignatures},
    traits::{EncodeBytes, block_contents::BlockHeader, node_implementation::NodeType},
};
use itertools::Itertools;
use jf_merkle_tree_compat::prelude::MerkleProof;
pub use sqlx::Executor;
use sqlx::{Encode, Execute, FromRow, QueryBuilder, Type, pool::Pool, query_builder::Separated};
use tracing::instrument;

use super::{
    Backend as _, Database, Db, DbKind, StateQueries as _,
    queries::{self, signatures::CertificateSource, state::collect_nodes_from_proofs},
};
use crate::{
    Header, Payload, QueryError, QueryResult,
    availability::{
        BlockQueryData, Certificate2, LeafQueryData, QueryableHeader, QueryablePayload,
        VidCommonQueryData,
    },
    data_source::{
        storage::{
            UpdateAvailabilityStorage,
            pruning::{PrunedHeightStorage, StrippedHeight},
        },
        update,
    },
    merklized_state::{MerklizedState, UpdateStateData},
    types::HeightIndexed,
};

/// When set to `true`, read transactions begin with
/// `SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY` (no `DEFERRABLE`),
/// so they start immediately instead of waiting for a safe serializable snapshot.
static NO_DEFERRABLE_ON_READ: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Configure whether read transactions on Postgres should omit `DEFERRABLE`.
///
/// When `true`, `Read::begin` issues `SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY`
/// (no `DEFERRABLE`) so the transaction starts immediately rather than waiting for a safe
/// serializable snapshot. Default: `true`. Call this once at startup based on the operator's
/// chosen configuration.
pub fn set_no_deferrable_on_read(value: bool) {
    NO_DEFERRABLE_ON_READ.store(value, std::sync::atomic::Ordering::Relaxed);
}

pub type Query<'q> = sqlx::query::Query<'q, Db, <Db as Database>::Arguments<'q>>;
pub type QueryAs<'q, T> = sqlx::query::QueryAs<'q, Db, T, <Db as Database>::Arguments<'q>>;

pub fn query(sql: &str) -> Query<'_> {
    sqlx::query(sql)
}

pub fn query_as<'q, T>(sql: &'q str) -> QueryAs<'q, T>
where
    T: for<'r> FromRow<'r, <Db as Database>::Row>,
{
    sqlx::query_as(sql)
}

/// Marker type indicating a transaction with read-write access to the database.
#[derive(Clone, Copy, Debug, Default)]
pub struct Write;

/// Marker type indicating a transaction with read-only access to the database.
#[derive(Clone, Copy, Debug, Default)]
pub struct Read;

/// Marker type indicating a transaction used for pruning deletes.
///
/// On Postgres this uses READ COMMITTED isolation instead of SERIALIZABLE to avoid predicate lock
/// conflicts between pruning DELETE and consensus INSERT operations.
#[derive(Clone, Copy, Debug, Default)]
pub struct Prune;

/// Trait for marker types indicating what type of access a transaction has to the database.
pub trait TransactionMode: Send + Sync {
    fn begin(
        conn: &mut <Db as Database>::Connection,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;

    fn display() -> &'static str;
}

impl TransactionMode for Write {
    async fn begin(conn: &mut <Db as Database>::Connection) -> anyhow::Result<()> {
        // SQLite automatically sets the read/write mode of a transactions based on the statements
        // in it. However, there is still a good reason to explicitly enable write mode right from
        // the start: if a transaction first executes a read statement and then a write statement,
        // it will be upgraded from a read transaction to a write transaction. Because this involves
        // obtaining a different kind of lock while already holding one, it can cause a deadlock,
        // e.g.:
        // * Transaction A executes a read statement, obtaining a read lock
        // * Transaction B executes a write statement and begins waiting for a write lock
        // * Transaction A executes a write statement and begins waiting for a write lock
        //
        // Transaction A can never obtain its write lock because it must first wait for transaction
        // B to get a write lock, which cannot happen because B is in turn waiting for A to release
        // its read lock.
        //
        // This type of deadlock cannot happen if transaction A immediately starts as a write, since
        // it will then only ever try to acquire one type of lock (a write lock). By working with
        // this restriction (transactions are either readers or writers, but never upgradable), we
        // avoid deadlock, we more closely imitate the concurrency semantics of postgres, and we
        // take advantage of the SQLite busy timeout, which may allow a transaction to acquire a
        // lock and succeed (after a small delay), even when there was a conflicting transaction in
        // progress. Whereas a deadlock is always an automatic rollback.
        //
        // The proper way to begin a write transaction in SQLite is with `BEGIN IMMEDIATE`. However,
        // sqlx does not expose any way to customize the `BEGIN` statement that starts a
        // transaction. A serviceable workaround is to perform some write statement before performing
        // any read statement, ensuring that the first lock we acquire is exclusive. A write
        // statement that has no actual effect on the database is suitable for this purpose, hence
        // the `WHERE false`.
        //
        // With Postgres things are much more straightforward: just tell Postgres we want a write
        // transaction immediately after opening it.
        let sql = match Db::KIND {
            DbKind::Sqlite => "UPDATE pruned_height SET id = id WHERE false",
            DbKind::Postgres => "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        };
        conn.execute(sql).await?;

        Ok(())
    }

    fn display() -> &'static str {
        "write"
    }
}

impl TransactionMode for Prune {
    async fn begin(conn: &mut <Db as Database>::Connection) -> anyhow::Result<()> {
        // SQLite: same as Write -- acquire an exclusive lock immediately to avoid deadlocks.
        //
        // Postgres: use READ COMMITTED to avoid predicate lock conflicts between pruning
        // DELETE and concurrent consensus INSERT operations. Pruning does not need SERIALIZABLE
        // guarantees since it only removes old data that is no longer read by consensus.
        let sql = match Db::KIND {
            DbKind::Sqlite => "UPDATE pruned_height SET id = id WHERE false",
            DbKind::Postgres => "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        };
        conn.execute(sql).await?;

        Ok(())
    }

    fn display() -> &'static str {
        "prune"
    }
}

/// Marker type indicating a transaction used for deferred-migration batches.
///
/// On Postgres this uses READ COMMITTED instead of SERIALIZABLE. Long-running backfill batches
/// that INSERT into and DELETE from tables consensus is also writing to (e.g. the merkle-tree
/// tables) trigger Serializable Snapshot Isolation predicate-lock conflicts and abort with
/// "could not serialize access". Backfill batches are designed to be idempotent (`ON CONFLICT`,
/// monotonic keyset cursors), so the weaker isolation is acceptable.
#[derive(Clone, Copy, Debug, Default)]
pub struct Backfill;

impl TransactionMode for Backfill {
    async fn begin(conn: &mut <Db as Database>::Connection) -> anyhow::Result<()> {
        // SQLite: same as Write -- acquire an exclusive lock immediately to avoid deadlocks.
        let sql = match Db::KIND {
            DbKind::Sqlite => "UPDATE pruned_height SET id = id WHERE false",
            DbKind::Postgres => "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        };
        conn.execute(sql).await?;

        Ok(())
    }

    fn display() -> &'static str {
        "backfill"
    }
}

impl TransactionMode for Read {
    async fn begin(conn: &mut <Db as Database>::Connection) -> anyhow::Result<()> {
        // With Postgres, we explicitly set the transaction mode to specify that we want the
        // strongest possible consistency semantics in case of competing transactions
        // (SERIALIZABLE), and we want to wait until this is possible rather than failing
        // (DEFERRABLE).
        //
        // Setting `ESPRESSO_NODE_POSTGRES_NO_DEFERRABLE=true` disables the DEFERRABLE
        // option, so that read transactions start immediately and may instead fail with a
        // serialization error if they conflict with a concurrent write. This trades start-up
        // latency for the chance of a retry, and is opt-in.
        //
        // With SQLite, there is nothing to be done here, as SQLite automatically starts
        // transactions in read-only mode, and always has serializable concurrency unless we
        // explicitly opt in to dirty reads with a pragma.
        if Db::KIND == DbKind::Postgres {
            let sql = if NO_DEFERRABLE_ON_READ.load(std::sync::atomic::Ordering::Relaxed) {
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY"
            } else {
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY, DEFERRABLE"
            };
            conn.execute(sql).await?;
        }

        Ok(())
    }

    fn display() -> &'static str {
        "read-only"
    }
}

#[derive(Clone, Copy, Debug)]
enum CloseType {
    Commit,
    Revert,
    Drop,
}

#[derive(Debug)]
struct TransactionMetricsGuard<Mode> {
    started_at: Instant,
    metrics: PoolMetrics,
    close_type: CloseType,
    _mode: PhantomData<Mode>,
}

impl<Mode: TransactionMode> TransactionMetricsGuard<Mode> {
    fn begin(metrics: PoolMetrics) -> Self {
        let started_at = Instant::now();
        tracing::trace!(mode = Mode::display(), ?started_at, "begin");
        metrics.open_transactions.update(1);

        Self {
            started_at,
            metrics,
            close_type: CloseType::Drop,
            _mode: Default::default(),
        }
    }

    fn set_closed(&mut self, t: CloseType) {
        self.close_type = t;
    }
}

impl<Mode> Drop for TransactionMetricsGuard<Mode> {
    fn drop(&mut self) {
        self.metrics
            .transaction_durations
            .add_point((self.started_at.elapsed().as_millis() as f64) / 1000.);
        self.metrics.open_transactions.update(-1);
        match self.close_type {
            CloseType::Commit => self.metrics.commits.add(1),
            CloseType::Revert => self.metrics.reverts.add(1),
            CloseType::Drop => self.metrics.drops.add(1),
        }
        tracing::trace!(started_at = ?self.started_at, reason = ?self.close_type, "close");
    }
}

/// An atomic SQL transaction.
#[derive(Debug, Deref, DerefMut)]
pub struct Transaction<Mode> {
    #[deref]
    #[deref_mut]
    inner: sqlx::Transaction<'static, Db>,
    metrics: TransactionMetricsGuard<Mode>,
}

impl<Mode: TransactionMode> Transaction<Mode> {
    pub(super) async fn new(pool: &Pool<Db>, metrics: PoolMetrics) -> anyhow::Result<Self> {
        let mut inner = pool.begin().await?;
        let metrics = TransactionMetricsGuard::begin(metrics);
        Mode::begin(inner.as_mut()).await?;
        Ok(Self { inner, metrics })
    }
}

impl<Mode: TransactionMode> update::Transaction for Transaction<Mode> {
    async fn commit(mut self) -> anyhow::Result<()> {
        self.inner.commit().await?;
        self.metrics.set_closed(CloseType::Commit);
        Ok(())
    }
    fn revert(mut self) -> impl Future + Send {
        async move {
            self.inner.rollback().await.unwrap();
            self.metrics.set_closed(CloseType::Revert);
        }
    }
}

/// A collection of parameters which can be bound to a SQL query.
///
/// This trait allows us to carry around hetergenous lists of parameters (e.g. tuples) and bind them
/// to a query at the last moment before executing. This means we can manipulate the parameters
/// independently of the query before executing it. For example, by requiring a trait bound of
/// `Params<'p> + Clone`, we get a list (or tuple) of parameters which can be cloned and then bound
/// to a query, which allows us to keep a copy of the parameters around in order to retry the query
/// if it fails.
///
/// # Lifetimes
///
/// A SQL [`Query`] with lifetime `'q` borrows from both it's SQL statement (`&'q str`) and its
/// parameters (bound via `bind<'q>`). Sometimes, though, it is necessary for the statement and its
/// parameters to have different (but overlapping) lifetimes. For example, the parameters might be
/// passed in and owned by the caller, while the query string is constructed in the callee and its
/// lifetime is limited to the callee scope. (See for example the [`upsert`](Transaction::upsert)
/// function which does exactly this.)
///
/// We could rectify this situation with a trait bound like `P: for<'q> Params<'q>`, meaning `P`
/// must be bindable to a query with a lifetime chosen by the callee. However, when `P` is an
/// associated type, such as an element of an iterator, as in
/// `<I as IntoIter>::Item: for<'q> Params<'q>`, [a current limitation](https://blog.rust-lang.org/2022/10/28/gats-stabilization.html#implied-static-requirement-from-higher-ranked-trait-bounds.)
/// in the Rust compiler then requires `P: 'static`, which we don't necessarily want: the caller
/// should be able to pass in a reference to avoid expensive cloning.
///
/// So, instead, we work around this by making it explicit in the [`Params`] trait that the lifetime
/// of the query we're binding to (`'q`) may be different than the lifetime of the parameters (`'p`)
/// as long as the parameters outlive the duration of the query (the `'p: 'q`) bound on the
/// [`bind`](Self::bind) function.
pub trait Params<'p> {
    fn bind<'q, 'r>(
        self,
        q: &'q mut Separated<'r, 'p, Db, &'static str>,
    ) -> &'q mut Separated<'r, 'p, Db, &'static str>
    where
        'p: 'r;
}

/// A collection of parameters with a statically known length.
///
/// This is a simple trick for enforcing at compile time that a list of parameters has a certain
/// length, such as matching the length of a list of column names. This can prevent easy mistakes
/// like leaving out a parameter. It is implemented for tuples up to length 8.
pub trait FixedLengthParams<'p, const N: usize>: Params<'p> {}

macro_rules! impl_tuple_params {
    ($n:literal, ($($t:ident,)+)) => {
        impl<'p,  $($t),+> Params<'p> for ($($t,)+)
        where $(
            $t: 'p +  Encode<'p, Db> + Type<Db>
        ),+{
            fn bind<'q, 'r>(self, q: &'q mut Separated<'r, 'p, Db, &'static str>) ->   &'q mut Separated<'r, 'p, Db, &'static str>
            where 'p: 'r,
            {
                #[allow(non_snake_case)]
                let ($($t,)+) = self;
                q $(
                    .push_bind($t)
                )+

            }
        }

        impl<'p, $($t),+> FixedLengthParams<'p, $n> for ($($t,)+)
        where $(
            $t: 'p + for<'q> Encode<'q, Db> + Type<Db>
        ),+ {
        }
    };
}

impl_tuple_params!(1, (T,));
impl_tuple_params!(2, (T1, T2,));
impl_tuple_params!(3, (T1, T2, T3,));
impl_tuple_params!(4, (T1, T2, T3, T4,));
impl_tuple_params!(5, (T1, T2, T3, T4, T5,));
impl_tuple_params!(6, (T1, T2, T3, T4, T5, T6,));
impl_tuple_params!(7, (T1, T2, T3, T4, T5, T6, T7,));
impl_tuple_params!(8, (T1, T2, T3, T4, T5, T6, T7, T8,));

pub fn build_where_in<'a, I>(
    query: &'a str,
    column: &'a str,
    values: I,
) -> QueryResult<(queries::QueryBuilder<'a>, String)>
where
    I: IntoIterator,
    I::Item: 'a + Encode<'a, Db> + Type<Db>,
{
    let mut builder = queries::QueryBuilder::default();
    let params = values
        .into_iter()
        .map(|v| Ok(format!("{} ", builder.bind(v)?)))
        .collect::<QueryResult<Vec<String>>>()?;

    if params.is_empty() {
        return Err(QueryError::Error {
            message: "failed to build WHERE IN query. No parameter found ".to_string(),
        });
    }

    let sql = format!(
        "{query} where {column} IN ({}) ",
        params.into_iter().join(",")
    );

    Ok((builder, sql))
}

/// Low-level, general database queries and mutation.
impl Transaction<Write> {
    /// Maximum number of parameters allowed in a single query.
    ///
    /// This should be safely under the hard limit imposed by the Postgres client, which is either
    /// 32,767 or 65,535.
    const STATEMENT_MAX_PARAMETERS: usize = 30_000;

    pub async fn upsert<'p, const N: usize, R>(
        &mut self,
        table: &str,
        columns: [&str; N],
        pk: impl IntoIterator<Item = &str>,
        rows: R,
    ) -> anyhow::Result<()>
    where
        R: IntoIterator,
        R::Item: 'p + FixedLengthParams<'p, N>,
    {
        let set_columns = columns
            .iter()
            .map(|col| format!("{col} = excluded.{col}"))
            .join(",");

        let columns_str = columns.iter().map(|col| format!("\"{col}\"")).join(",");

        let pk = pk.into_iter().join(",");

        let rows: Vec<_> = rows.into_iter().collect();
        let num_rows = rows.len();

        if num_rows == 0 {
            tracing::warn!("trying to upsert 0 rows into {table}, this has no effect");
            return Ok(());
        }

        // For very large upserts, we might need to proceed in chunks to avoid exceeding the maximum
        // number of parameters in a single statement.
        let rows_per_chunk = Self::STATEMENT_MAX_PARAMETERS / N;
        let mut rows = rows.into_iter();
        loop {
            let chunk = rows.by_ref().take(rows_per_chunk).collect::<Vec<_>>();
            if chunk.is_empty() {
                break;
            }
            let num_rows = chunk.len();
            tracing::debug!(num_rows, "upsert chunk");

            let mut query_builder =
                QueryBuilder::new(format!("INSERT INTO \"{table}\" ({columns_str}) "));
            query_builder.push_values(chunk, |mut b, row| {
                row.bind(&mut b);
            });
            query_builder.push(format!(" ON CONFLICT ({pk}) DO UPDATE SET {set_columns}"));

            let query = query_builder.build();
            let statement = query.sql();

            let res = self.execute(query).await.inspect_err(|err| {
                tracing::error!(statement, "error in statement execution: {err:#}");
            })?;
            let rows_modified = res.rows_affected() as usize;
            if rows_modified != num_rows {
                let error = format!(
                    "unexpected number of rows modified: expected {num_rows}, got \
                     {rows_modified}. query: {statement}"
                );
                tracing::error!(error);
                bail!(error);
            }
        }
        Ok(())
    }
}

/// Pruning mutations, run under READ COMMITTED isolation on Postgres.
impl Transaction<Prune> {
    /// Delete a batch of data for pruning.
    ///
    /// Payloads/vid_common are GC'd after header deletion using NOT EXISTS. Under READ
    /// COMMITTED, if a concurrent insert holds a lock on a payload row, the DELETE waits
    /// and re-evaluates with a fresh snapshot after the insert commits. If the payload was
    /// already deleted, the inserting SERIALIZABLE transaction gets a serialization error
    /// and retries, recreating the payload.
    ///
    /// Deletes at most `cert2_limit` cert2s at or below `height`, the lowest first.
    #[instrument(skip(self))]
    pub(super) async fn delete_batch(
        &mut self,
        height: u64,
        cert2_limit: u64,
    ) -> anyhow::Result<()> {
        let res = query("DELETE FROM transactions WHERE block_height <= $1")
            .bind(height as i64)
            .execute(self.as_mut())
            .await
            .context("deleting transactions")?;
        tracing::debug!(rows_affected = res.rows_affected(), "pruned transactions");

        let res = query("DELETE FROM leaf2 WHERE height <= $1")
            .bind(height as i64)
            .execute(self.as_mut())
            .await
            .context("deleting leaf2")?;
        tracing::debug!(rows_affected = res.rows_affected(), "pruned leaf2");

        self.delete_cert2s(height, cert2_limit).await?;
        self.delete_signatures(height).await?;

        let res = query("DELETE FROM header WHERE height <= $1")
            .bind(height as i64)
            .execute(self.as_mut())
            .await
            .context("deleting headers")?;
        tracing::debug!(rows_affected = res.rows_affected(), "pruned headers");

        // Only a deleted header can leave a payload or VID common row unreferenced, so there is
        // nothing to collect when no header was deleted. Orphans left behind by an earlier
        // failure are collected by the next batch that does delete a header, which on a live chain
        // is within the next pruner run, since the retention cutoff keeps moving forward.
        if res.rows_affected() == 0 {
            return Ok(());
        }

        let res = query(
            "DELETE FROM payload AS p
             WHERE NOT EXISTS (
                SELECT 1 FROM header AS h
                WHERE h.payload_hash = p.hash AND h.ns_table = p.ns_table
             )",
        )
        .execute(self.as_mut())
        .await
        .context("garbage collecting payloads")?;
        tracing::debug!(
            rows_affected = res.rows_affected(),
            "garbage collected payloads"
        );

        let res = query(
            "DELETE FROM vid_common AS v
             WHERE NOT EXISTS (
                SELECT 1 FROM header AS h
                WHERE h.payload_hash = v.hash
             )",
        )
        .execute(self.as_mut())
        .await
        .context("garbage collecting VID common")?;
        tracing::debug!(
            rows_affected = res.rows_affected(),
            "garbage collected VID common"
        );

        Ok(())
    }

    /// Delete the lowest `limit` cert2s at or below `height`.
    ///
    /// Every reader of a cert2 needs the leaf at its height too, so cert2s are pruned with the
    /// leaves. The limit keeps a batch small on a node that has a backlog of cert2s from versions
    /// that did not prune them.
    async fn delete_cert2s(&mut self, height: u64, limit: u64) -> anyhow::Result<()> {
        // Neither backend has a portable `DELETE ... LIMIT`.
        let res = query(
            "DELETE FROM cert2 WHERE height IN (
                SELECT height FROM cert2 WHERE height <= $1 ORDER BY height LIMIT $2
             )",
        )
        .bind(height as i64)
        .bind(limit as i64)
        .execute(self.as_mut())
        .await
        .context("deleting cert2")?;
        tracing::debug!(rows_affected = res.rows_affected(), "pruned cert2");
        Ok(())
    }

    /// Record the height of the latest pruned merklized state.
    pub(super) async fn save_state_pruned_height(&mut self, height: u64) -> anyhow::Result<()> {
        query(
            "INSERT INTO pruned_height (id, last_height) VALUES ($1, $2) ON CONFLICT (id) DO \
             UPDATE SET last_height = EXCLUDED.last_height",
        )
        .bind(Self::STATE_PRUNED_HEIGHT_ID)
        .bind(height as i64)
        .execute(self.as_mut())
        .await
        .context("updating state pruned height")?;
        Ok(())
    }

    /// Prune merklized state tables for the batch of heights `from..=to`.
    ///
    /// Only deletes nodes having `created <= to` that are not the newest node at their position.
    ///
    /// A table with no rows created in `from..=to` is skipped. This is exact because a node only
    /// becomes deletable once a newer version of it is created, and consecutive batches tile the
    /// heights without gaps, so every version is seen by exactly one batch's probe. The delete
    /// only looks up versions superseded by a row created in `from..=to`, so it relies on no state
    /// being written below the pruned height. On Postgres it also relies on the batches below
    /// `from` having run, so each path has at most one version below `from`. Any older version
    /// left below it is never deleted.
    #[instrument(skip(self))]
    pub(super) async fn delete_state_batch(
        &mut self,
        state_tables: impl Debug + IntoIterator<Item: Display>,
        from: u64,
        to: u64,
    ) -> anyhow::Result<()> {
        for state_table in state_tables {
            let probe = format!(
                "SELECT 1 FROM {state_table} WHERE created >= $1 AND created <= $2 LIMIT 1"
            );
            if query(&probe)
                .bind(from as i64)
                .bind(to as i64)
                .fetch_optional(self.as_mut())
                .await?
                .is_none()
            {
                tracing::debug!(%state_table, from, to, "no state rows created in batch");
                continue;
            }

            let delete = match Db::KIND {
                DbKind::Sqlite => {
                    // SQLite removes a deleted row's index entries in the same statement, so its
                    // unbounded range only ever reads live versions.
                    format!(
                        "DELETE FROM {state_table} WHERE (path, created) IN (
                       SELECT old.path, old.created
                       FROM (SELECT path, max(created) AS latest FROM {state_table}
                             WHERE created >= $1 AND created <= $2 GROUP BY path) AS n
                       JOIN {state_table} AS old ON old.path = n.path AND old.created < n.latest
                     )"
                    )
                },
                DbKind::Postgres => {
                    // Postgres underestimates how many distinct paths a state table has, so it would
                    // hash-join the window against a full scan of the table. `OFFSET 0` stops it from
                    // flattening the lateral lookup into that join, keeping one primary key range scan
                    // per path. Dropping it makes the batch cost grow with the table again.
                    //
                    // The lookup stops at `from` instead of reading every older version of the path. A
                    // deleted row stays in the index until vacuum, so a range from the start of a path
                    // rewritten every block walks every version earlier batches deleted, and each
                    // batch is slower than the last. Below `from` only the newest version is left, and
                    // a backward scan reaches it first.
                    format!(
                        "DELETE FROM {state_table} WHERE ctid = ANY (ARRAY(
                       SELECT old.ctid
                       FROM (SELECT path, max(created) AS latest FROM {state_table}
                             WHERE created >= $1 AND created <= $2 GROUP BY path) AS n
                       CROSS JOIN LATERAL (
                         (SELECT o.ctid FROM {state_table} AS o
                          WHERE o.path = n.path AND o.created >= $1 AND o.created < n.latest
                          OFFSET 0)
                         UNION ALL
                         (SELECT o.ctid FROM {state_table} AS o
                          WHERE o.path = n.path AND o.created < $1
                          ORDER BY o.created DESC LIMIT 1)
                       ) AS old
                     ))"
                    )
                },
            };
            self.execute(query(&delete).bind(from as i64).bind(to as i64))
                .await?;
        }

        Ok(())
    }
}

impl<Mode> Transaction<Mode> {
    pub const PRUNED_HEIGHT_ID: i32 = 1;
    pub const STATE_PRUNED_HEIGHT_ID: i32 = 2;
    pub(super) const STATE_START_HEIGHT_ID: i32 = 3;
    /// The key of the only row of `stripped_height`.
    const STRIPPED_HEIGHT_ID: i32 = 1;
}

/// Query service specific mutations.
impl Transaction<Write> {
    /// Record the height of the latest pruned header, and return the height now stored.
    ///
    /// A lower height than the stored one leaves it as is. The pruner and a fresh pruned start both
    /// write it, and a pruner run reads its starting height long before it writes. If a fresh
    /// pruned start saves its height in between, a plain overwrite would move the height back down,
    /// and the fetches of missing parents would then download the whole history. The plain
    /// `upsert` helper can neither keep the larger value nor return the stored one.
    pub(crate) async fn save_pruned_height(&mut self, height: u64) -> anyhow::Result<u64> {
        let stmt = format!(
            "INSERT INTO pruned_height (id, last_height) VALUES ($1, $2)
             ON CONFLICT (id) DO UPDATE SET last_height = {MAX_FN}(pruned_height.last_height, \
             excluded.last_height)
             RETURNING last_height",
            MAX_FN = Db::MAX_FN,
        );
        let (stored,) = query_as::<(i64,)>(&stmt)
            .bind(Self::PRUNED_HEIGHT_ID)
            .bind(height as i64)
            .fetch_one(self.as_mut())
            .await
            .context("updating pruned height")?;
        Ok(stored as u64)
    }
}

#[cfg(test)]
#[async_trait]
impl crate::testing::consensus::SavePrunedHeight for Transaction<Write> {
    async fn save_pruned_height(&mut self, height: u64) -> anyhow::Result<()> {
        Transaction::<Write>::save_pruned_height(self, height).await?;
        Ok(())
    }

    async fn save_stripped_height(&mut self, stripped: StrippedHeight) -> anyhow::Result<()> {
        Transaction::<Write>::save_stripped_height(self, stripped).await?;
        Ok(())
    }
}

#[cfg(test)]
impl<Mode> Transaction<Mode> {
    /// Record how far signatures are deleted, and return the height now stored.
    ///
    /// A lower height than the stored one leaves it as is, as the signatures up to the stored one
    /// are gone. The first height and the epoch height stay the ones that were stored first.
    pub(super) async fn save_stripped_height(
        &mut self,
        stripped: StrippedHeight,
    ) -> anyhow::Result<u64> {
        let stmt = format!(
            "INSERT INTO stripped_height (id, first_height, last_height, epoch_height)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (id) DO UPDATE SET last_height = {MAX_FN}(stripped_height.last_height, \
             excluded.last_height)
             RETURNING last_height",
            MAX_FN = Db::MAX_FN,
        );
        let (stored,) = query_as::<(i64,)>(&stmt)
            .bind(Self::STRIPPED_HEIGHT_ID)
            .bind(stripped.first_height as i64)
            .bind(stripped.height as i64)
            .bind(stripped.epoch_height as i64)
            .fetch_one(self.as_mut())
            .await
            .context("updating stripped height")?;
        Ok(stored as u64)
    }
}

impl<Types> UpdateAvailabilityStorage<Types> for Transaction<Write>
where
    Types: NodeType,
    Payload<Types>: QueryablePayload<Types>,
    Header<Types>: QueryableHeader<Types>,
{
    async fn insert_cert2(
        &mut self,
        height: u64,
        cert2: Certificate2<Types>,
    ) -> anyhow::Result<()> {
        let (cert2, signatures) = cert2.strip_signatures();
        // A fetch can end after its height was stripped.
        if cert2.has_digest_form()
            && let Some(stripped) = self.load_stripped_height().await?
            && stripped.is_cert2_stripped(height)
        {
            return Ok(());
        }
        let cert2_json = serde_json::to_value(&cert2)?;
        self.upsert(
            "cert2",
            ["height", "data"],
            ["height"],
            [(height as i64, cert2_json)],
        )
        .await
        .context("inserting cert2")?;
        self.insert_signatures(height, CertificateSource::Cert2, signatures)
            .await
    }

    async fn insert_leaf_range<'a>(
        &mut self,
        leaves: impl Send + IntoIterator<IntoIter: Send, Item = &'a LeafQueryData<Types>>,
    ) -> anyhow::Result<()> {
        let leaves = leaves.into_iter();

        // Ignore leaves below the pruned height.
        let pruned_height = self.load_pruned_height().await?;
        let leaves = leaves.skip_while(|leaf| pruned_height.is_some_and(|h| leaf.height() <= h));

        // While we don't necessarily have the full block for these leaves yet, we can initialize
        // the header and leaf tables with block metadata taken from the leaves.
        let (header_rows, leaf_rows, signatures): (Vec<_>, Vec<_>, Vec<_>) = leaves
            .map(|leaf| {
                let header_json = serde_json::to_value(leaf.leaf().block_header())
                    .context("failed to serialize header")?;
                let header_row = (
                    leaf.height() as i64,
                    leaf.block_hash().to_string(),
                    leaf.leaf().block_header().payload_commitment().to_string(),
                    leaf.leaf().block_header().ns_table(),
                    header_json,
                    leaf.leaf().block_header().timestamp() as i64,
                );

                let (stripped_leaf, signatures) = leaf.leaf().clone().strip_signatures();
                let leaf_json =
                    serde_json::to_value(&stripped_leaf).context("failed to serialize leaf")?;
                // The signatures of the QC are not stored. The `justify_qc` of the next leaf
                // certifies this one too, and is stored with its signatures.
                let (stripped_qc, _) = leaf.qc().clone().strip_signatures();
                let qc_json =
                    serde_json::to_value(&stripped_qc).context("failed to serialize QC")?;
                let leaf_row = (
                    leaf.height() as i64,
                    leaf.hash().to_string(),
                    leaf.block_hash().to_string(),
                    leaf_json,
                    qc_json,
                );

                anyhow::Ok((header_row, leaf_row, (leaf.height(), signatures)))
            })
            .process_results(|iter| iter.multiunzip())?;

        self.upsert(
            "header",
            [
                "height",
                "hash",
                "payload_hash",
                "ns_table",
                "data",
                "timestamp",
            ],
            ["height"],
            header_rows,
        )
        .await
        .context("inserting headers")?;

        // Insert the leaves themselves, which reference the header rows we created.
        self.upsert(
            "leaf2",
            ["height", "hash", "block_hash", "leaf", "qc"],
            ["height"],
            leaf_rows,
        )
        .await
        .context("inserting leaves")?;

        let stripped = self.load_stripped_height().await?;
        for (height, signatures) in signatures {
            if !stripped.is_some_and(|stripped| stripped.is_leaf_stripped(height)) {
                self.insert_signatures(height, CertificateSource::Leaf, signatures)
                    .await?;
            }
        }
        Ok(())
    }

    async fn insert_block_range<'a>(
        &mut self,
        blocks: impl Send + IntoIterator<IntoIter: Send, Item = &'a BlockQueryData<Types>>,
    ) -> anyhow::Result<()> {
        let blocks = blocks.into_iter();

        // Ignore blocks below the pruned height.
        let pruned_height = self.load_pruned_height().await?;
        let blocks = blocks.skip_while(|block| pruned_height.is_some_and(|h| block.height() <= h));

        let (payload_rows, tx_rows): (Vec<_>, Vec<_>) = blocks
            .map(|block| {
                let payload_row = (
                    block.payload_hash().to_string(),
                    block.header().ns_table(),
                    block.size() as i32,
                    block.num_transactions() as i32,
                    block.payload.encode().as_ref().to_vec(),
                );

                let tx_rows = block.enumerate().map(|(txn_ix, txn)| {
                    let ns_id = block.header().namespace_id(&txn_ix.ns_index).unwrap();
                    (
                        txn.commit().to_string(),
                        block.height() as i64,
                        txn_ix.ns_index.into(),
                        ns_id.into(),
                        txn_ix.position as i64,
                    )
                });

                (payload_row, tx_rows)
            })
            .unzip();
        let tx_rows = tx_rows.into_iter().flatten().collect::<Vec<_>>();

        // Multiple blocks in the range might have the same payload. We must filter out such
        // duplicates, because SQL does not allow conflicting rows in a single upsert statement.
        let payload_rows = payload_rows
            .into_iter()
            .unique_by(|(hash, ns_table, ..)| (hash.clone(), ns_table.clone()));

        self.upsert(
            "payload",
            ["hash", "ns_table", "size", "num_transactions", "data"],
            ["hash", "ns_table"],
            payload_rows,
        )
        .await
        .context("inserting payloads")?;

        // Index the transactions and namespaces in the block.
        if !tx_rows.is_empty() {
            self.upsert(
                "transactions",
                ["hash", "block_height", "ns_index", "ns_id", "position"],
                ["block_height", "ns_id", "position"],
                tx_rows,
            )
            .await
            .context("inserting transactions")?;
        }

        Ok(())
    }

    async fn insert_vid_range<'a>(
        &mut self,
        vid: impl Send
        + IntoIterator<
            IntoIter: Send,
            Item = (&'a VidCommonQueryData<Types>, Option<&'a VidShare>),
        >,
    ) -> anyhow::Result<()> {
        let vid = vid.into_iter();

        // Ignore objects below the pruned height.
        let pruned_height = self.load_pruned_height().await?;
        let vid = vid.skip_while(|(common, _)| pruned_height.is_some_and(|h| common.height() <= h));

        let (common_rows, share_rows): (Vec<_>, Vec<_>) = vid
            .map(|(common, share)| {
                let common_data = bincode::serialize(common.common())
                    .context("failed to serialize VID common data")?;
                let common_row = (common.payload_hash().to_string(), common_data);

                let share_row = if let Some(share) = share {
                    let share_data =
                        bincode::serialize(&share).context("failed to serialize VID share")?;
                    Some((common.height() as i64, share_data))
                } else {
                    None
                };

                anyhow::Ok((common_row, share_row))
            })
            .process_results(|iter| iter.unzip())?;
        let share_rows = share_rows.into_iter().flatten().collect::<Vec<_>>();

        // Multiple blocks in the range might have the same VID common. We must filter out such
        // duplicates, because SQL does not allow conflicting rows in a single upsert statement.
        let common_rows = common_rows.into_iter().unique_by(|(hash, ..)| hash.clone());

        self.upsert("vid_common", ["hash", "data"], ["hash"], common_rows)
            .await
            .context("inserting VID common")?;

        if !share_rows.is_empty() {
            let mut q = QueryBuilder::new("WITH rows (height, share) AS (");
            q.push_values(share_rows, |mut q, (height, share)| {
                q.push_bind(height).push_bind(share);
            });
            q.push(
                ") UPDATE header SET vid_share = rows.share
                FROM rows
                WHERE header.height = rows.height",
            );
            q.build()
                .execute(self.as_mut())
                .await
                .context("inserting VID shares")?;
        }

        Ok(())
    }
}

#[async_trait]
impl<Types: NodeType, State: MerklizedState<Types, ARITY>, const ARITY: usize>
    UpdateStateData<Types, State, ARITY> for Transaction<Write>
{
    async fn set_last_state_height(&mut self, height: usize) -> anyhow::Result<()> {
        self.upsert(
            "last_merklized_state_height",
            ["id", "height"],
            ["id"],
            [(1i32, height as i64)],
        )
        .await?;

        Ok(())
    }

    async fn set_state_pruned_height(&mut self, height: u64) -> anyhow::Result<()> {
        self.upsert(
            "pruned_height",
            ["id", "last_height"],
            ["id"],
            [(Self::STATE_PRUNED_HEIGHT_ID, height as i64)],
        )
        .await
        .context("updating state pruned height")
    }

    async fn set_state_start_height(&mut self, height: u64) -> anyhow::Result<()> {
        self.upsert(
            "pruned_height",
            ["id", "last_height"],
            ["id"],
            [(Self::STATE_START_HEIGHT_ID, height as i64)],
        )
        .await
        .context("updating state start height")
    }

    async fn insert_merkle_nodes(
        &mut self,
        proof: MerkleProof<State::Entry, State::Key, State::T, ARITY>,
        traversal_path: Vec<usize>,
        block_number: u64,
    ) -> anyhow::Result<()> {
        let proofs = vec![(proof, traversal_path)];
        UpdateStateData::<Types, State, ARITY>::insert_merkle_nodes_batch(
            self,
            proofs,
            block_number,
        )
        .await
    }

    async fn insert_merkle_nodes_batch(
        &mut self,
        proofs: Vec<(
            MerkleProof<State::Entry, State::Key, State::T, ARITY>,
            Vec<usize>,
        )>,
        block_number: u64,
    ) -> anyhow::Result<()> {
        if proofs.is_empty() {
            return Ok(());
        }

        let block_number = block_number as i64;

        let (mut all_nodes, all_hashes) = collect_nodes_from_proofs(&proofs)?;
        let hashes: Vec<Vec<u8>> = all_hashes.into_iter().collect();

        let nodes_hash_ids = Db::insert_hashes(self, hashes).await?;

        for (node, children, hash) in &mut all_nodes {
            node.created = block_number;
            node.hash_id = *nodes_hash_ids.get(&*hash).ok_or(QueryError::Error {
                message: "Missing node hash".to_string(),
            })?;

            if let Some(children) = children {
                let children_hashes = children
                    .iter()
                    .map(|c| nodes_hash_ids.get(c).copied())
                    .collect::<Option<Vec<i64>>>()
                    .ok_or(QueryError::Error {
                        message: "Missing child hash".to_string(),
                    })?;

                node.children = Some(children_hashes.into());
            }
        }

        Db::upsert_nodes::<Types, State, ARITY>(
            all_nodes.into_iter().map(|(n, ..)| n).collect(),
            self,
        )
        .await?;

        Ok(())
    }
}

/// Probes used by the pruner to skip over spans of heights that have no rows.
impl<Mode: TransactionMode> Transaction<Mode> {
    /// The lowest header height at or above `from`, if any.
    ///
    /// Probing `header` alone is enough to find the first populated height: `leaf2` and
    /// `transactions` reference `header(height)` with `ON DELETE CASCADE`, so no height has rows
    /// in those tables without a header row.
    pub(super) async fn first_header_height_from(
        &mut self,
        from: u64,
    ) -> anyhow::Result<Option<u64>> {
        let (height,) =
            query_as::<(Option<i64>,)>("SELECT MIN(height) FROM header WHERE height >= $1")
                .bind(from as i64)
                .fetch_one(self.as_mut())
                .await
                .context("probing first header height")?;
        Ok(height.map(|height| height as u64))
    }

    /// The highest height up to `to` for which the certificates and payloads of the blocks from
    /// `from` on take at most `max_bytes`. The first block counts as fitting whatever its size.
    pub(super) async fn last_height_within(
        &mut self,
        from: u64,
        to: u64,
        max_bytes: u64,
    ) -> anyhow::Result<u64> {
        // Neither function reads the value itself.
        let size = match Db::KIND {
            DbKind::Sqlite => "octet_length",
            DbKind::Postgres => "pg_column_size",
        };
        let sql = format!(
            "SELECT l.height, CAST({size}(l.leaf) + {size}(l.qc) + COALESCE({size}(c.data), 0)
                    + COALESCE(p.size, 0)
                    + COALESCE((SELECT SUM({size}(s.signatures)) FROM certificate_signatures AS s
                                WHERE s.height = l.height), 0) AS BIGINT)
             FROM leaf2 AS l
             JOIN header AS h ON h.height = l.height
             LEFT JOIN payload AS p ON p.hash = h.payload_hash AND p.ns_table = h.ns_table
             LEFT JOIN cert2 AS c ON c.height = l.height
             WHERE l.height >= $1 AND l.height <= $2
             ORDER BY l.height"
        );
        let blocks = query_as::<(i64, i64)>(&sql)
            .bind(from as i64)
            .bind(to as i64)
            .fetch_all(self.as_mut())
            .await
            .context("measuring the next pruning batch")?;

        let mut bytes = 0;
        let fitting = blocks.iter().take_while(|(_, size)| {
            bytes += size.unsigned_abs();
            bytes <= max_bytes
        });
        let first_left_out = blocks.get(fitting.count().max(1));
        Ok(first_left_out.map_or(to, |(height, _)| *height as u64 - 1))
    }

    /// The lowest `created` height at or above `from` across `state_tables`, if any.
    ///
    /// This runs once per state table per batch and relies on an index led by `created`, as does
    /// the anti-join delete in `delete_state_batch`. A table without one turns both into a full
    /// scan per batch.
    pub(super) async fn first_state_height_from(
        &mut self,
        state_tables: impl IntoIterator<Item: Display>,
        from: u64,
    ) -> anyhow::Result<Option<u64>> {
        let mut first: Option<i64> = None;
        for table in state_tables {
            let sql = format!("SELECT MIN(created) FROM {table} WHERE created >= $1");
            let (height,) = query_as::<(Option<i64>,)>(&sql)
                .bind(from as i64)
                .fetch_one(self.as_mut())
                .await
                .with_context(|| format!("probing first state height in {table}"))?;
            first = match (first, height) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        Ok(first.map(|height| height as u64))
    }
}

#[async_trait]
impl<Mode: TransactionMode> PrunedHeightStorage for Transaction<Mode> {
    async fn load_pruned_height(&mut self) -> anyhow::Result<Option<u64>> {
        let Some((height,)) =
            query_as::<(i64,)>("SELECT last_height FROM pruned_height WHERE id = $1 LIMIT 1")
                .bind(Self::PRUNED_HEIGHT_ID)
                .fetch_optional(self.as_mut())
                .await
                .context("loading pruned height")?
        else {
            return Ok(None);
        };
        Ok(Some(height as u64))
    }

    async fn load_state_pruned_height(&mut self) -> anyhow::Result<Option<u64>> {
        let Some((height,)) =
            query_as::<(i64,)>("SELECT last_height FROM pruned_height WHERE id = $1 LIMIT 1")
                .bind(Self::STATE_PRUNED_HEIGHT_ID)
                .fetch_optional(self.as_mut())
                .await
                .context("loading state pruned height")?
        else {
            return Ok(None);
        };
        Ok(Some(height as u64))
    }

    async fn load_stripped_height(&mut self) -> anyhow::Result<Option<StrippedHeight>> {
        let stripped = query_as::<(i64, i64, i64)>(
            "SELECT first_height, last_height, epoch_height FROM stripped_height WHERE id = $1",
        )
        .bind(Self::STRIPPED_HEIGHT_ID)
        .fetch_optional(self.as_mut())
        .await
        .context("loading stripped height")?;
        Ok(
            stripped.map(|(first_height, height, epoch_height)| StrippedHeight {
                first_height: first_height as u64,
                height: height as u64,
                epoch_height: epoch_height as u64,
            }),
        )
    }
}

#[derive(Clone, Debug)]
pub(super) struct PoolMetrics {
    open_transactions: Box<dyn Gauge>,
    transaction_durations: Box<dyn Histogram>,
    commits: Box<dyn Counter>,
    reverts: Box<dyn Counter>,
    drops: Box<dyn Counter>,
}

impl PoolMetrics {
    pub(super) fn new(metrics: &(impl Metrics + ?Sized)) -> Self {
        Self {
            open_transactions: metrics.create_gauge("open_transactions".into(), None),
            transaction_durations: metrics
                .create_histogram("transaction_duration".into(), Some("s".into())),
            commits: metrics.create_counter("committed_transactions".into(), None),
            reverts: metrics.create_counter("reverted_transactions".into(), None),
            drops: metrics.create_counter("dropped_transactions".into(), None),
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        super::{SqlStorage, testing::TmpDb},
        *,
    };
    use crate::data_source::{
        Transaction as _, VersionedDataSource, storage::sql::StorageConnectionType,
    };

    #[tokio::test]
    #[test_log::test]
    async fn test_upsert_many_rows() {
        let db = TmpDb::init().await;
        let storage = SqlStorage::connect(db.config(), StorageConnectionType::Sequencer)
            .await
            .unwrap();

        let mut tx = storage.write().await.unwrap();
        query(
            "CREATE TABLE test (
                a INT PRIMARY KEY,
                b INT,
                c INT
            )",
        )
        .execute(tx.as_mut())
        .await
        .unwrap();
        tx.commit().await.unwrap();

        // use a non-integer number of chunks.
        let n = (2 * Transaction::STATEMENT_MAX_PARAMETERS
            + (Transaction::STATEMENT_MAX_PARAMETERS / 2)) as i32;
        let rows = (0..n).map(|i| (i, i, i)).collect::<Vec<_>>();

        let mut tx = storage.write().await.unwrap();
        tx.upsert("test", ["a", "b", "c"], ["a"], rows.clone())
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut tx = storage.read().await.unwrap();
        assert_eq!(
            rows,
            query_as("SELECT * FROM test ORDER BY a")
                .fetch_all(tx.as_mut())
                .await
                .unwrap()
        );
    }
}
