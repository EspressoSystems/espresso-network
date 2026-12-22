//! The chain in SQLite, for a deployment in one process.
//!
//! The tables are laid out as in Postgres. One process uses the database, so a write is announced
//! to the [`changes`](Backend::changes) of this backend once it commits, and writes wait for each
//! other: each begins with the database's write lock, which also keeps the floor as a write read
//! it until the write commits.
//!
//! For items and for each part, the store keeps a height below which nothing is missing, so that a
//! search for what is missing starts there. The search advances it first.

use std::{
    ops::{Range, RangeInclusive},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{NamespaceId, Transaction as EspressoTransaction};
use hotshot_types::data::BlockNumber;
use sqlx::{QueryBuilder, Row as _, Sqlite as Lite, SqlitePool, Transaction};
use store_api::{
    Bounds, HeightTotals, Lookup, Missing, Order, Part, PayloadIndex, RangeTotals, TableSize,
    Totals, TransactionPlace, TransactionRank,
};
use tokio::sync::watch;

use super::{
    backend::{Backend, Limit, Read, Row, seconds_up},
    sql::{
        ADVANCE_STEPS, ALL_NAMESPACES, ITEMS, PRUNE_BATCH, PlaceRow, ReadRow, block, clamped,
        height_totals_of, id, int, location_columns, namespace_bound, place_of, reads_of, uint,
    },
};

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "chain_migrations";

/// The migrations of the tables, in order.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "V1__init",
        include_str!("../../migrations/sqlite/chain/V1__init.sql"),
    ),
    (
        "V2__leases",
        include_str!("../../migrations/sqlite/chain/V2__leases.sql"),
    ),
];

/// The current time in milliseconds since the Unix epoch, in SQL.
const NOW_MS: &str = "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)";

/// How many rows one statement inserts.
///
/// Each row binds three values, and SQLite takes 32766 at most.
const ROWS_PER_INSERT: usize = 1000;

/// Raises the complete height of kind $3 by up to $2 heights; see the Postgres backend.
const ADVANCE: &str = "
WITH RECURSIVE
  s AS (SELECT kind, max(height, (SELECT height FROM chain_floor)) AS lo
          FROM chain_complete WHERE kind = $3),
  r (kind, lo, height) AS (
      SELECT kind, lo, lo FROM s
       WHERE EXISTS (SELECT 1 FROM chain_items i WHERE i.height = s.lo)
         AND (s.kind = $1 OR EXISTS (SELECT 1 FROM chain_parts p
                                      WHERE p.height = s.lo AND p.part = s.kind))
      UNION ALL
      SELECT kind, lo, height + 1 FROM r
       WHERE r.height + 1 < r.lo + $2
         AND EXISTS (SELECT 1 FROM chain_items i WHERE i.height = r.height + 1)
         AND (r.kind = $1 OR EXISTS (SELECT 1 FROM chain_parts p
                                      WHERE p.height = r.height + 1 AND p.part = r.kind))),
  n AS (SELECT s.kind, COALESCE(m.top + 1, s.lo) AS height
          FROM s LEFT JOIN (SELECT kind, max(height) AS top FROM r GROUP BY kind) m USING (kind))
UPDATE chain_complete SET height = n.height FROM n
 WHERE chain_complete.kind = n.kind AND n.height > chain_complete.height";

/// Up to $3 ranges of heights without an item in [$1, $2); see the Postgres backend.
const MISSING_ITEMS: &str = "
WITH l AS (SELECT f.height AS floor, max($1, f.height, c.height) AS lo
             FROM chain_floor f, chain_complete c WHERE c.kind = $5),
     b AS (SELECT lo, max(lo, min($2, COALESCE(
                  (SELECT max(height) FROM chain_items WHERE height >= l.floor), 0))) AS hi
             FROM l),
     h AS (SELECT i.height FROM chain_items i, b WHERE i.height >= b.lo AND i.height < b.hi
           UNION ALL SELECT lo - 1 FROM b
           UNION ALL SELECT hi FROM b)
SELECT height + 1 AS start, next AS \"end\"
  FROM (SELECT height, lead(height) OVER (ORDER BY height) AS next FROM h) t
 WHERE next - height > 1
 ORDER BY height * $4 LIMIT $3";

/// Up to $3 runs of heights in [$1, $2) with an item but without part $5; see the Postgres
/// backend.
const MISSING_PARTS: &str = "
WITH m AS (SELECT i.height FROM chain_items i
             LEFT JOIN chain_parts p ON p.height = i.height AND p.part = $5
            WHERE i.height >= max($1, (SELECT height FROM chain_floor),
                                  (SELECT height FROM chain_complete WHERE kind = $5))
              AND i.height < $2 AND p.height IS NULL)
SELECT min(height) AS start, max(height) + 1 AS \"end\"
  FROM (SELECT height, height - row_number() OVER (ORDER BY height) AS run FROM m) r
 GROUP BY run ORDER BY min(height) * $4 LIMIT $3";

#[derive(Debug)]
pub(crate) struct Sqlite {
    pool: SqlitePool,
    changes: watch::Sender<u64>,
}

impl Sqlite {
    /// The chain in the database of `pool`.
    ///
    /// This applies the [`MIGRATIONS`] the database lacks.
    pub(crate) async fn new(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate_sqlite(&pool, MIGRATIONS_TABLE, MIGRATIONS).await?;
        // A kind added since the last start gets its row here.
        let mut tx = locked(&pool).await?;
        for kind in [ITEMS].into_iter().chain(Part::ALL.map(id)) {
            sqlx::query(
                "INSERT INTO chain_complete (kind, height) VALUES ($1, 0) ON CONFLICT DO NOTHING",
            )
            .bind(kind)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Self {
            pool,
            changes: watch::channel(0).0,
        })
    }

    /// Commits `tx`, a write, and announces it.
    ///
    /// A commit that fails is announced too; a needless announcement only wakes readers.
    async fn commit(&self, tx: Transaction<'_, Lite>) -> anyhow::Result<()> {
        let committed = tx.commit().await;
        self.changes.send_modify(|n| *n += 1);
        Ok(committed?)
    }
}

#[async_trait]
impl Backend for Sqlite {
    async fn put(
        &self,
        height: BlockNumber,
        row: Option<Row>,
        parts: Vec<(Part, Bytes)>,
    ) -> anyhow::Result<()> {
        let mut tx = locked(&self.pool).await?;
        let floor: i64 = sqlx::query_scalar("SELECT height FROM chain_floor")
            .fetch_one(&mut *tx)
            .await?;
        if height < block(floor)? {
            return Ok(());
        }
        let height = int(*height)?;
        let mut changed = false;
        if let Some(row) = row {
            let inserted = sqlx::query(
                "INSERT INTO chain_items (height, block_hash, header, payload, time, item)
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
            )
            .bind(height)
            .bind(AsRef::<[u8]>::as_ref(&row.block_hash))
            .bind(AsRef::<[u8]>::as_ref(&row.header))
            .bind(AsRef::<[u8]>::as_ref(&row.payload))
            .bind(int(row.time)?)
            .bind(&row.item[..])
            .execute(&mut *tx)
            .await?
            .rows_affected();
            changed = inserted > 0;
        }
        for (part, data) in parts {
            // The index also goes to the tables its queries read. It is kept as given too, so that
            // a migration can rebuild them.
            let inserted = sqlx::query(
                "INSERT INTO chain_parts (height, part, data) VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(height)
            .bind(id(part))
            .bind(&data[..])
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                continue;
            }
            changed = true;
            if part == Part::Index {
                let index: PayloadIndex = store_api::encoding::decode(&data)?;
                put_index(&mut tx, height, &index).await?;
            }
        }
        if !changed {
            return Ok(());
        }
        self.commit(tx).await
    }

    /// Raises the floor in a transaction of its own, then deletes in small ones.
    ///
    /// Writers wait for each transaction, so each stays short. Reads ignore the rows before the
    /// floor that are not deleted yet. A prune cut short leaves them for the next prune to delete.
    async fn prune_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        let mut tx = locked(&self.pool).await?;
        let raised = sqlx::query("UPDATE chain_floor SET height = $1 WHERE height < $1")
            .bind(clamped(*height))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if raised > 0 {
            self.commit(tx).await?;
        } else {
            tx.commit().await?;
        }
        let floor: i64 = sqlx::query_scalar("SELECT height FROM chain_floor")
            .fetch_one(&self.pool)
            .await?;
        for table in [
            "chain_items",
            "chain_parts",
            "chain_transactions",
            "chain_totals",
        ] {
            let sql = format!(
                "DELETE FROM {table} WHERE rowid IN
                   (SELECT rowid FROM {table} WHERE height < $1 LIMIT $2)"
            );
            loop {
                let mut tx = locked(&self.pool).await?;
                let query = sqlx::query(&sql).bind(floor).bind(PRUNE_BATCH);
                let deleted = query.execute(&mut *tx).await?.rows_affected();
                tx.commit().await?;
                if deleted == 0 {
                    break;
                }
            }
        }
        Ok(())
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    async fn lease(&self, name: &str, holder: &str, ttl: Duration) -> anyhow::Result<bool> {
        // Leases whose time ran out long ago go, so that leases on passing work do not pile up.
        let mut tx = locked(&self.pool).await?;
        sqlx::query(&format!(
            "DELETE FROM chain_leases WHERE expires < {NOW_MS} - 3600000"
        ))
        .execute(&mut *tx)
        .await?;
        let held: Option<String> = sqlx::query_scalar(&format!(
            "INSERT INTO chain_leases (name, holder, expires) VALUES ($1, $2, {NOW_MS} + $3)
             ON CONFLICT (name) DO UPDATE SET holder = excluded.holder, expires = excluded.expires
              WHERE chain_leases.holder = excluded.holder OR chain_leases.expires < {NOW_MS}
             RETURNING holder"
        ))
        .bind(name)
        .bind(holder)
        .bind(clamped(u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(held.is_some())
    }

    async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        let mut tx = self.pool.begin().await?;
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master
              WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
              ORDER BY name",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut tables = Vec::with_capacity(names.len());
        for name in names {
            let quoted = name.replace('"', "\"\"");
            let count = format!("SELECT count(*) FROM \"{quoted}\"");
            let rows: i64 = sqlx::query_scalar(&count).fetch_one(&mut *tx).await?;
            tables.push(TableSize {
                name,
                rows: u64::try_from(rows)?,
                bytes: None,
            });
        }
        Ok(tables)
    }

    async fn read_range(
        &self,
        heights: Range<BlockNumber>,
        parts: &[Part],
        limit: Limit,
    ) -> anyhow::Result<Vec<Read>> {
        // The ids are this crate's own numbers, so they go into the statement as they are.
        let ids: Vec<String> = parts.iter().map(|part| id(*part).to_string()).collect();
        let ids = ids.join(", ");
        // `before` is the bytes of the items and parts before each item, so the answer ends with
        // the item that reaches the limit, and always holds the first.
        let sql = format!(
            "WITH sized AS (
               SELECT i.height, i.item,
                      length(i.item) + COALESCE((
                        SELECT sum(CASE WHEN p.part = $3 THEN 0 ELSE length(p.data) END)
                          FROM chain_parts p
                         WHERE p.height = i.height AND p.part IN ({ids})), 0) AS size
                 FROM chain_items i
                WHERE i.height >= max($1, (SELECT height FROM chain_floor)) AND i.height < $2
                ORDER BY i.height
                LIMIT $4
             ), chosen AS (
               SELECT height, item FROM (
                 SELECT height, item, sum(size) OVER (ORDER BY height) - size AS before FROM sized
               ) s
                WHERE before < max($5, 1)
             )
             SELECT c.height, c.item, p.part,
                    CASE WHEN p.part = $3 THEN X'' ELSE p.data END AS data
               FROM chosen c
             LEFT JOIN chain_parts p ON p.height = c.height AND p.part IN ({ids})
             ORDER BY c.height"
        );
        let rows: Vec<ReadRow> = sqlx::query_as(&sql)
            .bind(clamped(*heights.start))
            .bind(clamped(*heights.end))
            .bind(id(Part::Index))
            .bind(clamped(limit.heights))
            .bind(clamped(limit.bytes))
            .fetch_all(&self.pool)
            .await?;
        reads_of(rows, parts)
    }

    async fn find(&self, lookup: &Lookup) -> anyhow::Result<Option<BlockNumber>> {
        let (sql, value): (_, [u8; 32]) = match *lookup {
            Lookup::BlockHash(commit) => (
                "SELECT height FROM chain_items
                  WHERE block_hash = $1 AND height >= (SELECT height FROM chain_floor)
                  ORDER BY height LIMIT 1",
                commit.into(),
            ),
            Lookup::Header(commit) => (
                "SELECT height FROM chain_items
                  WHERE header = $1 AND height >= (SELECT height FROM chain_floor)
                  ORDER BY height LIMIT 1",
                commit.into(),
            ),
            Lookup::Payload(commit) => (
                "SELECT height FROM chain_items
                  WHERE payload = $1 AND height >= (SELECT height FROM chain_floor)
                  ORDER BY height LIMIT 1",
                *commit.as_ref(),
            ),
            Lookup::Before(time) => {
                let height: Option<i64> = sqlx::query_scalar(
                    "SELECT max(height) FROM chain_items
                      WHERE time < $1 AND height >= (SELECT height FROM chain_floor)",
                )
                .bind(clamped(seconds_up(time)))
                .fetch_one(&self.pool)
                .await?;
                return height.map(block).transpose();
            },
            Lookup::Cert2From(from) => {
                let height: Option<i64> = sqlx::query_scalar(
                    "SELECT p.height FROM chain_parts p
                       JOIN chain_items i ON i.height = p.height
                      WHERE p.part = $1 AND p.height >= max($2, (SELECT height FROM chain_floor))
                      ORDER BY p.height LIMIT 1",
                )
                .bind(id(Part::Cert2))
                .bind(clamped(*from))
                .fetch_optional(&self.pool)
                .await?;
                return height.map(block).transpose();
            },
        };
        let height: Option<i64> = sqlx::query_scalar(sql)
            .bind(&value[..])
            .fetch_optional(&self.pool)
            .await?;
        height.map(block).transpose()
    }

    async fn bounds(&self) -> anyhow::Result<Bounds> {
        let (floor, newest): (i64, Option<i64>) = sqlx::query_as(
            "SELECT f.height, (SELECT max(height) FROM chain_items WHERE height >= f.height)
               FROM chain_floor f",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(Bounds {
            floor: block(floor)?,
            newest: newest.map(block).transpose()?,
        })
    }

    async fn missing(
        &self,
        what: Missing,
        within: Range<BlockNumber>,
        limit: usize,
        order: Order,
    ) -> anyhow::Result<Vec<Range<BlockNumber>>> {
        let kind = match what {
            Missing::Item => ITEMS,
            Missing::Part(part) => id(part),
        };
        loop {
            let mut tx = locked(&self.pool).await?;
            let advanced = sqlx::query(ADVANCE)
                .bind(ITEMS)
                .bind(ADVANCE_STEPS)
                .bind(kind)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            tx.commit().await?;
            if advanced == 0 {
                break;
            }
        }
        let query = match what {
            Missing::Item => sqlx::query(MISSING_ITEMS),
            Missing::Part(_) => sqlx::query(MISSING_PARTS),
        };
        let direction: i64 = match order {
            Order::OldestFirst => 1,
            Order::NewestFirst => -1,
        };
        let rows = query
            .bind(clamped(*within.start))
            .bind(clamped(*within.end))
            .bind(clamped(limit as u64))
            .bind(direction)
            .bind(kind)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| Ok(block(row.try_get("start")?)?..block(row.try_get("end")?)?))
            .collect()
    }

    async fn find_transaction(
        &self,
        hash: Commitment<EspressoTransaction>,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        let row: Option<PlaceRow> = sqlx::query_as(
            "SELECT t.hash, t.height, t.position, t.namespace, t.in_namespace, t.start_byte,
                    t.end_byte
               FROM chain_transactions t
               JOIN chain_items i ON i.height = t.height
              WHERE t.hash = $1 AND t.height >= (SELECT height FROM chain_floor)
              ORDER BY t.height, t.position LIMIT 1",
        )
        .bind(AsRef::<[u8]>::as_ref(&hash))
        .fetch_optional(&self.pool)
        .await?;
        row.map(place_of).transpose()
    }

    async fn transaction_at(
        &self,
        height: BlockNumber,
        position: u64,
    ) -> anyhow::Result<Option<TransactionPlace>> {
        let row: Option<PlaceRow> = sqlx::query_as(
            "SELECT t.hash, t.height, t.position, t.namespace, t.in_namespace, t.start_byte,
                    t.end_byte
               FROM chain_transactions t
               JOIN chain_items i ON i.height = t.height
              WHERE t.height = $1 AND t.position = $2
                AND t.height >= (SELECT height FROM chain_floor)
              LIMIT 1",
        )
        .bind(clamped(*height))
        .bind(clamped(position))
        .fetch_optional(&self.pool)
        .await?;
        row.map(place_of).transpose()
    }

    async fn transaction_places(
        &self,
        height: BlockNumber,
        namespace: Option<NamespaceId>,
        from: u64,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        // Every stored namespace fits a 64-bit integer, so none is stored under one that does not.
        let namespace = match namespace {
            None => None,
            Some(namespace) => match i64::try_from(namespace.0) {
                Ok(namespace) => Some(namespace),
                Err(_) => return Ok(Vec::new()),
            },
        };
        let rows: Vec<PlaceRow> = sqlx::query_as(
            "SELECT t.hash, t.height, t.position, t.namespace, t.in_namespace, t.start_byte,
                    t.end_byte
               FROM chain_transactions t
               JOIN chain_items i ON i.height = t.height
              WHERE t.height = $1 AND t.position >= $2
                AND ($3 IS NULL OR t.namespace = $3)
                AND t.height >= (SELECT height FROM chain_floor)
              ORDER BY t.position LIMIT $4",
        )
        .bind(clamped(*height))
        .bind(clamped(from))
        .bind(namespace)
        .bind(clamped(limit as u64))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(place_of).collect()
    }

    async fn transactions_before(
        &self,
        at: Option<TransactionRank>,
        namespace: Option<NamespaceId>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let at = at.unwrap_or(TransactionRank {
            height: BlockNumber::new(u64::MAX),
            namespace: NamespaceId(u64::MAX),
            index_in_namespace: u64::MAX,
        });
        let rows: Vec<PlaceRow> = match namespace {
            None => {
                sqlx::query_as(
                    "SELECT t.hash, t.height, t.position, t.namespace, t.in_namespace, \
                     t.start_byte,
                            t.end_byte
                       FROM chain_transactions t
                       JOIN chain_items i ON i.height = t.height
                      WHERE (t.height, t.namespace, t.in_namespace) <= ($1, $2, $3)
                        AND t.height >= (SELECT height FROM chain_floor)
                      ORDER BY t.height DESC, t.namespace DESC, t.in_namespace DESC
                      LIMIT $4",
                )
                .bind(clamped(*at.height))
                .bind(clamped(at.namespace.0))
                .bind(clamped(at.index_in_namespace))
                .bind(clamped(limit as u64))
                .fetch_all(&self.pool)
                .await?
            },
            Some(namespace) => {
                // Every stored namespace fits a 64-bit integer, so none is stored under one that
                // does not.
                let (Ok(id), Some((height, index))) =
                    (i64::try_from(namespace.0), namespace_bound(at, namespace))
                else {
                    return Ok(Vec::new());
                };
                sqlx::query_as(
                    "SELECT t.hash, t.height, t.position, t.namespace, t.in_namespace, \
                     t.start_byte,
                            t.end_byte
                       FROM chain_transactions t
                       JOIN chain_items i ON i.height = t.height
                      WHERE t.namespace = $1 AND (t.height, t.in_namespace) <= ($2, $3)
                        AND t.height >= (SELECT height FROM chain_floor)
                      ORDER BY t.height DESC, t.in_namespace DESC
                      LIMIT $4",
                )
                .bind(id)
                .bind(height)
                .bind(index)
                .bind(clamped(limit as u64))
                .fetch_all(&self.pool)
                .await?
            },
        };
        rows.into_iter().map(place_of).collect()
    }

    async fn transactions_with_hash(
        &self,
        hash: Commitment<EspressoTransaction>,
        limit: usize,
    ) -> anyhow::Result<Vec<TransactionPlace>> {
        let rows: Vec<PlaceRow> = sqlx::query_as(
            "SELECT t.hash, t.height, t.position, t.namespace, t.in_namespace, t.start_byte,
                    t.end_byte
               FROM chain_transactions t
               JOIN chain_items i ON i.height = t.height
              WHERE t.hash = $1 AND t.height >= (SELECT height FROM chain_floor)
              ORDER BY t.height DESC, t.namespace DESC, t.in_namespace DESC
              LIMIT $2",
        )
        .bind(AsRef::<[u8]>::as_ref(&hash))
        .bind(clamped(limit as u64))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(place_of).collect()
    }

    async fn height_totals(&self, height: BlockNumber) -> anyhow::Result<Option<HeightTotals>> {
        let rows: Vec<(i64, i64, i64, bool)> = sqlx::query_as(
            "SELECT t.namespace, t.transactions, t.bytes, t.refused
               FROM chain_totals t
               JOIN chain_items i ON i.height = t.height
              WHERE t.height = $1 AND t.height >= (SELECT height FROM chain_floor)
              ORDER BY t.namespace",
        )
        .bind(clamped(*height))
        .fetch_all(&self.pool)
        .await?;
        height_totals_of(rows)
    }

    async fn totals(
        &self,
        heights: RangeInclusive<BlockNumber>,
        namespace: Option<NamespaceId>,
    ) -> anyhow::Result<RangeTotals> {
        // Every stored namespace fits a 64-bit integer, so none is stored under one that does not.
        let namespace = match namespace {
            None => Some(ALL_NAMESPACES),
            Some(namespace) => i64::try_from(namespace.0).ok(),
        };
        let (transactions, bytes, refused): (i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(CASE WHEN t.namespace = $1 THEN t.transactions END), 0),
                    COALESCE(SUM(CASE WHEN t.namespace = $1 THEN t.bytes END), 0),
                    COUNT(CASE WHEN t.namespace = $4 AND t.refused THEN 1 END)
               FROM chain_totals t
               JOIN chain_items i ON i.height = t.height
              WHERE t.namespace IN ($1, $4) AND t.height <= $3
                AND t.height >= max($2, (SELECT height FROM chain_floor))",
        )
        .bind(namespace)
        .bind(clamped(**heights.start()))
        .bind(clamped(**heights.end()))
        .bind(ALL_NAMESPACES)
        .fetch_one(&self.pool)
        .await?;
        Ok(RangeTotals {
            totals: Totals {
                transactions: uint(transactions)?,
                bytes: uint(bytes)?,
            },
            refused: uint(refused)?,
        })
    }
}

/// A transaction holding the database's write lock until it ends.
///
/// A transaction that only reads at first takes the lock at its first write, and fails if another
/// one took it in between; taking it at the start makes writes wait for each other instead.
async fn locked(pool: &SqlitePool) -> anyhow::Result<Transaction<'static, Lite>> {
    Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
}

/// Writes `index`, the index of the payload of `height`, to the tables its queries read.
async fn put_index(
    tx: &mut Transaction<'_, Lite>,
    height: i64,
    index: &PayloadIndex,
) -> anyhow::Result<()> {
    let locations = index.locations()?;
    let transactions = index
        .transactions
        .iter()
        .zip(&locations)
        .enumerate()
        .map(|(position, (hash, location))| {
            Ok((
                AsRef::<[u8]>::as_ref(hash),
                int(position as u64)?,
                location_columns(location)?,
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    for chunk in transactions.chunks(ROWS_PER_INSERT) {
        let mut insert = QueryBuilder::<Lite>::new(
            "INSERT INTO chain_transactions
               (hash, height, position, namespace, in_namespace, start_byte, end_byte) ",
        );
        insert.push_values(chunk, |mut row, (hash, position, columns)| {
            row.push_bind(*hash)
                .push_bind(height)
                .push_bind(*position)
                .push_bind(columns.0)
                .push_bind(columns.1)
                .push_bind(columns.2)
                .push_bind(columns.3);
        });
        insert.push(" ON CONFLICT DO NOTHING");
        insert.build().execute(&mut **tx).await?;
    }
    let mut totals = vec![(ALL_NAMESPACES, index.total, index.refused.is_some())];
    for (namespace, total) in &index.namespaces {
        totals.push((int(namespace.0)?, *total, false));
    }
    for (namespace, total, refused) in totals {
        sqlx::query(
            "INSERT INTO chain_totals (height, namespace, transactions, bytes, refused)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(height)
        .bind(namespace)
        .bind(int(total.transactions)?)
        .bind(int(total.bytes)?)
        .bind(refused)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::{
        chain::conformance::{h, index, row, tx},
        sqlite::tmp_pool,
    };

    #[tokio::test]
    async fn conforms() {
        let dir = tempfile::tempdir().unwrap();
        let mut n = 0;
        crate::chain::conformance::conformance(|| {
            n += 1;
            let path = dir.path().join(format!("chain-{n}.db"));
            async move { Sqlite::new(tmp_pool(&path).await).await.unwrap() }
        })
        .await;
    }

    /// The tables are listed by name with their counted rows, and with no size, which SQLite does
    /// not tell.
    #[tokio::test]
    async fn lists_the_tables_with_their_rows() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Sqlite::new(tmp_pool(&dir.path().join("chain.db")).await)
            .await
            .unwrap();
        for height in 0..2 {
            backend
                .put(h(height), Some(row(height, height)), Vec::new())
                .await
                .unwrap();
        }
        let tables = backend.table_sizes().await.unwrap();
        let names: Vec<_> = tables.iter().map(|table| table.name.as_str()).collect();
        assert!(names.is_sorted(), "{names:?}");
        let items = tables.iter().find(|table| table.name == "chain_items");
        let items = items.expect("the items are listed");
        assert_eq!((items.rows, items.bytes), (2, None));
    }

    /// Rows before the floor that a prune has not deleted yet are not read.
    ///
    /// The next prune deletes them.
    #[tokio::test]
    async fn reads_ignore_rows_before_the_floor() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Sqlite::new(tmp_pool(&dir.path().join("chain.db")).await)
            .await
            .unwrap();
        for height in 0..3 {
            let parts = vec![index(&[height as u8], &[(7, 1, 1)])];
            backend
                .put(h(height), Some(row(height, height)), parts)
                .await
                .unwrap();
        }
        // A prune cut short after it raised the floor.
        sqlx::query("UPDATE chain_floor SET height = 2")
            .execute(&backend.pool)
            .await
            .unwrap();

        assert_eq!(backend.read(h(1), &Part::ALL).await.unwrap(), None);
        let lookup = Lookup::BlockHash(row(1, 1).block_hash);
        assert_eq!(backend.find(&lookup).await.unwrap(), None);
        let before = Lookup::Before(SystemTime::UNIX_EPOCH + Duration::from_secs(2));
        assert_eq!(backend.find(&before).await.unwrap(), None);
        let bounds = Bounds {
            floor: h(2),
            newest: Some(h(2)),
        };
        assert_eq!(backend.bounds().await.unwrap(), bounds);
        assert_eq!(backend.find_transaction(tx(1)).await.unwrap(), None);
        let totals = backend.totals(h(0)..=h(9), None).await.unwrap();
        assert_eq!(totals.totals.transactions, 1);

        backend.prune_below(h(2)).await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM chain_transactions")
            .fetch_one(&backend.pool)
            .await
            .unwrap();
        assert_eq!(left, 1);
    }

    /// An index with more transactions than one insert takes is stored whole.
    #[tokio::test]
    async fn a_large_index_is_stored_whole() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Sqlite::new(tmp_pool(&dir.path().join("chain.db")).await)
            .await
            .unwrap();
        let count = 2 * ROWS_PER_INSERT + 1;
        let hash = |n: usize| {
            let mut raw = [0; 32];
            raw[..8].copy_from_slice(&(n as u64).to_le_bytes());
            Commitment::from_raw(raw)
        };
        let totals = Totals {
            transactions: count as u64,
            bytes: count as u64,
        };
        let index = PayloadIndex {
            transactions: (0..count).map(hash).collect(),
            namespaces: vec![(NamespaceId::from(7u32), totals)],
            total: totals,
            ranges: (0..count as u64).map(|n| n..n + 1).collect(),
            ..Default::default()
        };
        let encoded = store_api::encoding::encode(&index).unwrap();
        let parts = vec![(Part::Index, encoded)];
        backend.put(h(0), Some(row(0, 0)), parts).await.unwrap();
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM chain_transactions")
            .fetch_one(&backend.pool)
            .await
            .unwrap();
        assert_eq!(stored, count as i64);
        let last = backend.find_transaction(hash(count - 1)).await.unwrap();
        let last = last.map(|place| (place.height, place.position));
        assert_eq!(last, Some((h(0), count as u64 - 1)));
    }
}
