//! The chain in Postgres, which several processes can share.
//!
//! Every process `LISTEN`s, and announces its writes with a `NOTIFY`, so a write by any process
//! reaches the [`changes`](Backend::changes) of all of them. The announcement is not part of the
//! write: a transaction that notifies holds a lock of the whole server while its commit is
//! flushed, so every notifying commit on the server would wait for the others. A task sends one
//! announcement after the writes that happened meanwhile, without waiting for the flush, so a
//! reader learns of a write a moment after it is committed. A write whose commit was cut short is
//! announced again a while later, in case it landed after the first announcement.
//!
//! For items and for each part, the store keeps a height below which nothing is missing, so that a
//! search for what is missing starts there. The search advances it first, so writers do not wait
//! for each other.

use std::{
    ops::{Range, RangeInclusive},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use committable::Commitment;
use espresso_types::{NamespaceId, Transaction as EspressoTransaction};
use hotshot_types::data::BlockNumber;
use sqlx::{PgPool, Postgres as Pg, Row as _, Transaction, postgres::PgListener};
use store_api::{
    Bounds, HeightTotals, Lookup, Missing, Order, Part, PayloadIndex, RangeTotals, TableSize,
    Totals, TransactionPlace, TransactionRank,
};
use tokio::{
    sync::{Notify, watch},
    task::JoinSet,
    time::{Instant, sleep, sleep_until},
};

use super::{
    backend::{Backend, Limit, Read, Row, seconds_up},
    sql::{
        ADVANCE_STEPS, ALL_NAMESPACES, ITEMS, PRUNE_BATCH, PlaceRow, ReadRow, block, clamped,
        height_totals_of, id, int, location_columns, namespace_bound, place_of, reads_of, uint,
    },
};
use crate::with_causes;

/// The channel writes are announced on.
const CHANNEL: &str = "chain_store";

/// The advisory lock that orders the migrations of processes that start together.
///
/// It is `chain` in ASCII, in the space of 64-bit keys.
const LOCK: i64 = 0x63_6861_696e;

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "chain_migrations";

/// The migrations of the tables, in order.
///
/// They must stay quick and touch only the schema: they run before the store can be used.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "V1__init",
        include_str!("../../migrations/postgres/chain/V1__init.sql"),
    ),
    (
        "V2__leases",
        include_str!("../../migrations/postgres/chain/V2__leases.sql"),
    ),
];

/// How long to wait before listening again after listening failed.
const RELISTEN_DELAY: Duration = Duration::from_secs(1);

/// How long the announcer waits after a write.
///
/// One announcement then covers the writes that come close together.
const NOTIFY_DELAY: Duration = Duration::from_millis(5);

/// How long to wait before announcing again after announcing failed.
const RENOTIFY_DELAY: Duration = Duration::from_millis(500);

/// How long after a commit that was cut short it is announced again.
const UNCERTAIN_COMMIT_DELAY: Duration = Duration::from_secs(1);

/// Raises the complete height of kind $3 by up to $2 heights.
///
/// A height has kind $1, [`ITEMS`], if it has an item, and the kind of a part if it has an item and
/// that part. Every height from the floor up to the complete height of a kind has the kind, so a
/// search for what misses it starts there. This walks on from the old complete height, one height
/// at a time.
const ADVANCE: &str = "
WITH RECURSIVE
  s AS (SELECT kind, GREATEST(height, (SELECT height FROM chain_floor)) AS lo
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
UPDATE chain_complete c SET height = n.height FROM n WHERE c.kind = n.kind AND n.height > c.height";

/// Up to $3 ranges of heights without an item in [$1, $2).
///
/// Only heights before the newest item count, and the search starts at the complete height of
/// kind $5, [`ITEMS`]. The heights before and after the window stand in for items, so a gap at
/// either end counts. $4 is 1 for the oldest first and -1 for the newest first.
const MISSING_ITEMS: &str = "
WITH l AS (SELECT f.height AS floor, GREATEST($1::BIGINT, f.height, c.height) AS lo
             FROM chain_floor f, chain_complete c WHERE c.kind = $5),
     b AS (SELECT lo, GREATEST(lo, LEAST($2::BIGINT, COALESCE(
                  (SELECT max(height) FROM chain_items WHERE height >= l.floor), 0))) AS hi
             FROM l),
     h AS (SELECT i.height FROM chain_items i, b WHERE i.height >= b.lo AND i.height < b.hi
           UNION ALL SELECT lo - 1 FROM b
           UNION ALL SELECT hi FROM b)
SELECT height + 1 AS start, next AS end
  FROM (SELECT height, lead(height) OVER (ORDER BY height) AS next FROM h) t
 WHERE next - height > 1
 ORDER BY height * $4 LIMIT $3";

/// Up to $3 runs of heights in [$1, $2) with an item but without part $5.
///
/// The search starts at the complete height of the part. The heights of a run less their rank
/// among the missing heights are one number. $4 is 1 for the oldest first and -1 for the newest
/// first.
const MISSING_PARTS: &str = "
WITH m AS (SELECT i.height FROM chain_items i
             LEFT JOIN chain_parts p ON p.height = i.height AND p.part = $5
            WHERE i.height >= GREATEST($1::BIGINT, (SELECT height FROM chain_floor),
                                       (SELECT height FROM chain_complete WHERE kind = $5))
              AND i.height < $2 AND p.height IS NULL)
SELECT min(height) AS start, max(height) + 1 AS end
  FROM (SELECT height, height - row_number() OVER (ORDER BY height) AS run FROM m) r
 GROUP BY run ORDER BY min(height) * $4 LIMIT $3";

#[derive(Debug)]
pub(crate) struct Postgres {
    pool: PgPool,
    changes: watch::Sender<u64>,

    /// Woken after each write, to announce it.
    written: Arc<Notify>,

    /// Woken after a commit that was cut short, to announce it again later.
    uncertain: Arc<Notify>,

    /// The tasks that listen and announce.
    ///
    /// They end with the backend.
    _tasks: JoinSet<()>,
}

impl Postgres {
    /// The chain in the database of `pool`.
    ///
    /// This applies the [`MIGRATIONS`] the database lacks.
    pub(crate) async fn new(pool: PgPool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate(&pool, LOCK, MIGRATIONS_TABLE, MIGRATIONS).await?;
        // A kind added since the last start gets its row here.
        let kinds: Vec<i16> = [ITEMS].into_iter().chain(Part::ALL.map(id)).collect();
        sqlx::query(
            "INSERT INTO chain_complete (kind, height) SELECT unnest($1::SMALLINT[]), 0
             ON CONFLICT DO NOTHING",
        )
        .bind(&kinds)
        .execute(&pool)
        .await?;
        let listener = subscribe(&pool).await?;
        let changes = watch::channel(0).0;
        let written = Arc::new(Notify::new());
        let uncertain = Arc::new(Notify::new());
        let mut tasks = JoinSet::new();
        tasks.spawn(listen(pool.clone(), listener, changes.clone()));
        tasks.spawn(announce(pool.clone(), written.clone(), uncertain.clone()));
        Ok(Self {
            pool,
            changes,
            written,
            uncertain,
            _tasks: tasks,
        })
    }
}

#[async_trait]
impl Backend for Postgres {
    async fn put(
        &self,
        height: BlockNumber,
        row: Option<Row>,
        parts: Vec<(Part, Bytes)>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        // Locked against pruning until `tx` ends.
        let floor: i64 = sqlx::query_scalar("SELECT height FROM chain_floor FOR SHARE")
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
            let inserted: Option<i32> = sqlx::query_scalar(
                "INSERT INTO chain_parts (height, part, data) VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING RETURNING 1",
            )
            .bind(height)
            .bind(id(part))
            .bind(&data[..])
            .fetch_optional(&mut *tx)
            .await?;
            if inserted.is_none() {
                continue;
            }
            changed = true;
            if part == Part::Index {
                let index: PayloadIndex = store_api::encoding::decode(&data)?;
                let positions = (0..index.transactions.len())
                    .map(|position| int(position as u64))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let hashes: Vec<&[u8]> = index.transactions.iter().map(AsRef::as_ref).collect();
                let columns = index
                    .locations()?
                    .iter()
                    .map(location_columns)
                    .collect::<anyhow::Result<Vec<_>>>()?;
                sqlx::query(
                    "INSERT INTO chain_transactions
                       (hash, height, position, namespace, in_namespace, start_byte, end_byte)
                     SELECT hash, $2, position, namespace, in_namespace, start_byte, end_byte
                       FROM UNNEST($1::BYTEA[], $3::BIGINT[], $4::BIGINT[], $5::BIGINT[],
                                   $6::BIGINT[], $7::BIGINT[])
                         AS t (hash, position, namespace, in_namespace, start_byte, end_byte)
                     ON CONFLICT DO NOTHING",
                )
                .bind(hashes)
                .bind(height)
                .bind(&positions)
                .bind(columns.iter().map(|c| c.0).collect::<Vec<_>>())
                .bind(columns.iter().map(|c| c.1).collect::<Vec<_>>())
                .bind(columns.iter().map(|c| c.2).collect::<Vec<_>>())
                .bind(columns.iter().map(|c| c.3).collect::<Vec<_>>())
                .execute(&mut *tx)
                .await?;
                let mut namespaces = vec![ALL_NAMESPACES];
                let mut transactions = vec![int(index.total.transactions)?];
                let mut bytes = vec![int(index.total.bytes)?];
                let mut refused = vec![index.refused.is_some()];
                for (namespace, totals) in &index.namespaces {
                    namespaces.push(int(namespace.0)?);
                    transactions.push(int(totals.transactions)?);
                    bytes.push(int(totals.bytes)?);
                    refused.push(false);
                }
                sqlx::query(
                    "INSERT INTO chain_totals (height, namespace, transactions, bytes, refused)
                     SELECT $1, namespace, transactions, bytes, refused
                       FROM UNNEST($2::BIGINT[], $3::BIGINT[], $4::BIGINT[], $5::BOOLEAN[])
                         AS t (namespace, transactions, bytes, refused)
                     ON CONFLICT DO NOTHING",
                )
                .bind(height)
                .bind(&namespaces)
                .bind(&transactions)
                .bind(&bytes)
                .bind(&refused)
                .execute(&mut *tx)
                .await?;
            }
        }
        if !changed {
            return Ok(());
        }
        self.commit(tx).await
    }

    /// Raises the floor in a transaction of its own, then deletes in small ones.
    ///
    /// Writers wait for the floor only while it is raised, not while the rows are deleted. Reads
    /// ignore the rows before the floor that are not deleted yet. A prune cut short leaves them
    /// for the next prune to delete.
    async fn prune_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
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
        for sql in [
            "DELETE FROM chain_items WHERE ctid = ANY(ARRAY(
                 SELECT ctid FROM chain_items WHERE height < $1 LIMIT $2
                    FOR UPDATE SKIP LOCKED))",
            "DELETE FROM chain_parts WHERE ctid = ANY(ARRAY(
                 SELECT ctid FROM chain_parts WHERE height < $1 LIMIT $2
                    FOR UPDATE SKIP LOCKED))",
            "DELETE FROM chain_transactions WHERE ctid = ANY(ARRAY(
                 SELECT ctid FROM chain_transactions WHERE height < $1 LIMIT $2
                    FOR UPDATE SKIP LOCKED))",
            "DELETE FROM chain_totals WHERE ctid = ANY(ARRAY(
                 SELECT ctid FROM chain_totals WHERE height < $1 LIMIT $2
                    FOR UPDATE SKIP LOCKED))",
        ] {
            loop {
                let query = sqlx::query(sql).bind(floor).bind(PRUNE_BATCH);
                if query.execute(&self.pool).await?.rows_affected() == 0 {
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
        // Times are the database's, so the holders' clocks do not matter. Leases whose time ran
        // out long ago go, so that leases on passing work do not pile up.
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM chain_leases WHERE expires < now() - interval '1 hour'")
            .execute(&mut *tx)
            .await?;
        let held: Option<String> = sqlx::query_scalar(
            "INSERT INTO chain_leases (name, holder, expires)
             VALUES ($1, $2, now() + $3 * interval '1 millisecond')
             ON CONFLICT (name) DO UPDATE SET holder = EXCLUDED.holder, expires = EXCLUDED.expires
              WHERE chain_leases.holder = EXCLUDED.holder OR chain_leases.expires < now()
             RETURNING holder",
        )
        .bind(name)
        .bind(holder)
        .bind(clamped(u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(held.is_some())
    }

    async fn table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        // A table dropped while it is read has no size. It is listed without one, as
        // `espresso-node` lists it, rather than failing the read.
        let rows: Vec<(String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT schemaname || '.' || relname, n_live_tup, pg_total_relation_size(relid)
               FROM pg_stat_user_tables
              ORDER BY 3 DESC NULLS LAST, 1",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(name, rows, bytes)| {
                Ok(TableSize {
                    name,
                    rows: u64::try_from(rows)?,
                    bytes: bytes.map(u64::try_from).transpose()?,
                })
            })
            .collect()
    }

    async fn read_range(
        &self,
        heights: Range<BlockNumber>,
        parts: &[Part],
        limit: Limit,
    ) -> anyhow::Result<Vec<Read>> {
        let ids: Vec<i16> = parts.iter().map(|part| id(*part)).collect();
        // `before` is the bytes of the items and parts before each item, so the answer ends with
        // the item that reaches the limit, and always holds the first.
        let rows: Vec<ReadRow> = sqlx::query_as(
            "WITH sized AS (
               SELECT i.height, i.item,
                      octet_length(i.item) + COALESCE((
                        SELECT sum(CASE WHEN p.part = $3 THEN 0 ELSE octet_length(p.data) END)
                          FROM chain_parts p
                         WHERE p.height = i.height AND p.part = ANY($4)), 0) AS size
                 FROM chain_items i
                WHERE i.height >= greatest($1, (SELECT height FROM chain_floor)) AND i.height < $2
                ORDER BY i.height
                LIMIT $5
             ), chosen AS (
               SELECT height, item FROM (
                 SELECT height, item, sum(size) OVER (ORDER BY height) - size AS before FROM sized
               ) s
                WHERE before < greatest($6, 1)
             )
             SELECT c.height, c.item, p.part,
                    CASE WHEN p.part = $3 THEN ''::BYTEA ELSE p.data END AS data
               FROM chosen c
             LEFT JOIN chain_parts p ON p.height = c.height AND p.part = ANY($4)
             ORDER BY c.height",
        )
        .bind(clamped(*heights.start))
        .bind(clamped(*heights.end))
        .bind(id(Part::Index))
        .bind(&ids)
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
                      WHERE p.part = $1 AND p.height >= greatest($2, (SELECT height FROM \
                     chain_floor))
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
        // Another search that advances the kind meanwhile has this one start earlier, not wrongly.
        loop {
            let mut tx = self.pool.begin().await?;
            let locked: Option<i16> = sqlx::query_scalar(
                "SELECT kind FROM chain_complete WHERE kind = $1 FOR UPDATE SKIP LOCKED",
            )
            .bind(kind)
            .fetch_optional(&mut *tx)
            .await?;
            if locked.is_none() {
                break;
            }
            // A lost advance is only done again, so its commit need not wait for the flush.
            sqlx::query("SET LOCAL synchronous_commit = off")
                .execute(&mut *tx)
                .await?;
            // A statement of its own, so that it sees every write committed before the lock.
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
        let query = query
            .bind(clamped(*within.start))
            .bind(clamped(*within.end))
            .bind(clamped(limit as u64))
            .bind(direction);
        let query = query.bind(kind);
        let rows = query.fetch_all(&self.pool).await?;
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
                AND ($3::BIGINT IS NULL OR t.namespace = $3)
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
        // Every stored namespace fits a `BIGINT`, so none is stored under one that does not.
        let namespace = match namespace {
            None => Some(ALL_NAMESPACES),
            Some(namespace) => i64::try_from(namespace.0).ok(),
        };
        let (transactions, bytes, refused): (i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(t.transactions) FILTER (WHERE t.namespace = $1), 0)::BIGINT,
                    COALESCE(SUM(t.bytes) FILTER (WHERE t.namespace = $1), 0)::BIGINT,
                    COUNT(*) FILTER (WHERE t.namespace = $4 AND t.refused)
               FROM chain_totals t
               JOIN chain_items i ON i.height = t.height
              WHERE t.namespace IN ($1, $4) AND t.height <= $3
                AND t.height >= GREATEST($2, (SELECT height FROM chain_floor))",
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

impl Postgres {
    /// Commits `tx`, a write, and has it announced.
    ///
    /// A commit that fails or is cut short may still land, so it is announced too, and again a
    /// while later; a needless announcement only wakes readers.
    async fn commit(&self, tx: Transaction<'_, Pg>) -> anyhow::Result<()> {
        struct Announce<'a> {
            backend: &'a Postgres,
            committed: bool,
        }

        impl Drop for Announce<'_> {
            fn drop(&mut self) {
                // The announcement reaches this backend too, later; readers here need not wait.
                self.backend.changes.send_modify(|n| *n += 1);
                self.backend.written.notify_one();
                if !self.committed {
                    self.backend.uncertain.notify_one();
                }
            }
        }

        let mut announce = Announce {
            backend: self,
            committed: false,
        };
        tx.commit().await?;
        announce.committed = true;
        Ok(())
    }
}

/// Turns announcements into changes.
///
/// A lost connection is followed by a change, since writes announced while it was down are missed.
/// The change comes once the store listens again, so that no write falls between the two.
async fn listen(pool: PgPool, mut listener: PgListener, changes: watch::Sender<u64>) {
    loop {
        // `try_recv`, unlike `recv`, reports a lost connection instead of reconnecting silently.
        match listener.try_recv().await {
            Ok(Some(_)) => changes.send_modify(|n| *n += 1),
            // sqlx has reconnected and listens again before it returns this.
            Ok(None) => {
                tracing::warn!("lost the connection listening for chain store writes; reconnected");
                changes.send_modify(|n| *n += 1);
            },
            // The pool's owner closed it: the store is no longer used.
            Err(sqlx::Error::PoolClosed) => return,
            // sqlx keeps a connection it does not take for lost, so a new listener replaces it.
            Err(err) => {
                tracing::warn!(
                    err = %with_causes(&err),
                    "listening for chain store writes failed; listening again",
                );
                listener = loop {
                    // Also before the first try, so that a recurring error is not retried at once.
                    sleep(RELISTEN_DELAY).await;
                    match subscribe(&pool).await {
                        Ok(listener) => break listener,
                        Err(sqlx::Error::PoolClosed) => return,
                        Err(err) => {
                            tracing::debug!(err = %with_causes(&err), "listening again failed")
                        },
                    }
                };
                changes.send_modify(|n| *n += 1);
            },
        }
    }
}

/// A listener on a connection of its own from `pool`, listening on [`CHANNEL`].
async fn subscribe(pool: &PgPool) -> Result<PgListener, sqlx::Error> {
    let mut listener = PgListener::connect_with(pool).await?;
    listener.listen(CHANNEL).await?;
    Ok(listener)
}

/// Announces the writes `written` tells of, and again [`UNCERTAIN_COMMIT_DELAY`] after the last
/// commit `uncertain` tells was cut short.
///
/// It announces once per [`NOTIFY_DELAY`] at most, for every write before it, in a transaction of
/// its own that does not wait for its commit to be flushed. A lost announcement only delays
/// readers, which take a lost connection for a change too.
async fn announce(pool: PgPool, written: Arc<Notify>, uncertain: Arc<Notify>) {
    // When to announce again for the commits that were cut short, if any were.
    let mut again: Option<Instant> = None;
    loop {
        tokio::select! {
            () = written.notified() => {},
            () = uncertain.notified() => {
                again = Some(Instant::now() + UNCERTAIN_COMMIT_DELAY);
                continue;
            },
            () = sleep_until(again.unwrap_or_else(Instant::now)), if again.is_some() => {
                again = None;
            },
        }
        sleep(NOTIFY_DELAY).await;
        loop {
            let notified = async {
                let mut tx = pool.begin().await?;
                sqlx::query("SET LOCAL synchronous_commit = off")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("SELECT pg_notify($1, '')")
                    .bind(CHANNEL)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            };
            let Err(err) = notified.await else {
                break;
            };
            if matches!(err, sqlx::Error::PoolClosed) {
                return;
            }
            tracing::warn!(
                err = %with_causes(&err),
                "announcing chain store writes failed; trying again",
            );
            sleep(RENOTIFY_DELAY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::{
        chain::conformance::{h, index, row, tx},
        tmp_postgres::TmpPostgres,
    };

    async fn backend(db: &TmpPostgres) -> Postgres {
        Postgres::new(db.pool().await).await.unwrap()
    }

    /// A backend over a new database of `db`.
    async fn fresh(db: &TmpPostgres, n: u32) -> Postgres {
        Postgres::new(db.fresh_pool(n).await).await.unwrap()
    }

    #[tokio::test]
    async fn conforms() {
        let db = TmpPostgres::init().await;
        let mut n = 0;
        crate::chain::conformance::conformance(|| {
            n += 1;
            fresh(&db, n)
        })
        .await;
    }

    /// A write by one process reaches the readers of another.
    ///
    /// A write that changes nothing is not announced.
    #[tokio::test]
    async fn announces_writes_to_other_backends() {
        let db = TmpPostgres::init().await;
        let writer = backend(&db).await;
        let reader = backend(&db).await;
        let mut changes = reader.changes();
        changes.borrow_and_update();

        writer.put(h(0), Some(row(0, 0)), Vec::new()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), changes.changed())
            .await
            .expect("the reader hears of the write")
            .unwrap();
        assert!(reader.read(h(0), &[]).await.unwrap().is_some());

        writer.put(h(0), Some(row(0, 0)), Vec::new()).await.unwrap();
        writer.prune_below(h(0)).await.unwrap();
        sleep(Duration::from_millis(500)).await;
        assert!(!changes.has_changed().unwrap(), "nothing changed");
    }

    /// The tables are listed with their schema and their size, largest first. The row counts are
    /// Postgres's estimates, which lag behind the writes, so they are not checked.
    #[tokio::test]
    async fn lists_the_tables_with_their_sizes() {
        let db = TmpPostgres::init().await;
        let backend = backend(&db).await;
        backend
            .put(h(0), Some(row(0, 0)), Vec::new())
            .await
            .unwrap();
        let tables = backend.table_sizes().await.unwrap();
        let items = tables
            .iter()
            .find(|table| table.name == "public.chain_items");
        let bytes = items.expect("the items are listed").bytes;
        assert!(bytes.is_some_and(|bytes| bytes > 0), "{bytes:?}");
        let sizes: Vec<_> = tables.iter().map(|table| table.bytes.unwrap()).collect();
        assert!(sizes.is_sorted_by(|a, b| a >= b), "{sizes:?}");
    }

    /// Rows before the floor that a prune has not deleted yet are not read.
    ///
    /// The next prune deletes them.
    #[tokio::test]
    async fn reads_ignore_rows_before_the_floor() {
        let db = TmpPostgres::init().await;
        let backend = backend(&db).await;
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
        assert_eq!(
            backend.bounds().await.unwrap(),
            Bounds {
                floor: h(2),
                newest: Some(h(2)),
            }
        );
        assert_eq!(backend.find_transaction(tx(1)).await.unwrap(), None);
        let totals = backend.totals(h(0)..=h(9), None).await.unwrap();
        assert_eq!(totals.totals.transactions, 1);

        backend.prune_below(h(2)).await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM chain_items WHERE height < 2")
            .fetch_one(&backend.pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    /// A search advances its kind's complete height to the first height without it.
    #[tokio::test]
    async fn complete_heights_follow_the_writes() {
        let db = TmpPostgres::init().await;
        let backend = backend(&db).await;
        let complete = |kind: i16| complete(&backend, kind);
        let vid = || vec![(Part::VidCommon, Bytes::from_static(b"v"))];
        let put = |height: u64, item: bool, parts: Vec<(Part, Bytes)>| {
            backend.put(h(height), item.then(|| row(height, 0)), parts)
        };
        put(0, true, Vec::new()).await.unwrap();
        put(2, true, Vec::new()).await.unwrap();
        put(1, false, vid()).await.unwrap();
        assert_eq!(complete(ITEMS).await.unwrap(), 1);
        assert_eq!(complete(id(Part::VidCommon)).await.unwrap(), 0);

        put(1, true, Vec::new()).await.unwrap();
        assert_eq!(complete(ITEMS).await.unwrap(), 3);
        put(0, false, vid()).await.unwrap();
        assert_eq!(complete(id(Part::VidCommon)).await.unwrap(), 2);

        backend.prune_below(h(5)).await.unwrap();
        put(5, true, Vec::new()).await.unwrap();
        assert_eq!(complete(ITEMS).await.unwrap(), 6, "counted from the floor");
    }

    /// Heights that writers in two processes fill concurrently all count once advanced.
    #[tokio::test]
    async fn concurrent_writes_all_count() {
        let db = TmpPostgres::init().await;
        let (even, odd) = (backend(&db).await, backend(&db).await);
        async fn write(backend: &Postgres, first: u64) {
            for height in (first..200).step_by(2) {
                let parts = vec![(Part::VidCommon, Bytes::from_static(b"v"))];
                backend
                    .put(h(height), Some(row(height, 0)), parts)
                    .await
                    .unwrap();
            }
        }

        tokio::join!(write(&even, 0), write(&odd, 1));
        let vid = Missing::Part(Part::VidCommon);
        let all = || h(0)..h(u64::MAX);
        let (items, vids) = tokio::join!(
            even.missing(Missing::Item, all(), 10, Order::OldestFirst),
            odd.missing(vid, all(), 10, Order::OldestFirst),
        );
        assert!(items.unwrap().is_empty());
        assert!(vids.unwrap().is_empty());
        assert_eq!(complete(&even, ITEMS).await.unwrap(), 200);
        assert_eq!(complete(&odd, id(Part::VidCommon)).await.unwrap(), 200);
        let certs = complete(&even, id(Part::CertsKnown)).await.unwrap();
        assert_eq!(certs, 0, "no height has it");
    }

    /// Writes racing a prune lose nothing from the floor on.
    ///
    /// Once the prune is done, nothing before the floor is left.
    #[tokio::test]
    async fn writes_racing_a_prune_keep_what_is_after_the_floor() {
        let db = TmpPostgres::init().await;
        let (writer, pruner) = (backend(&db).await, backend(&db).await);
        let write = async {
            for height in 0..200 {
                writer
                    .put(h(height), Some(row(height, 0)), Vec::new())
                    .await
                    .unwrap();
            }
        };
        let prune = async {
            for floor in [50, 100] {
                sleep(Duration::from_millis(20)).await;
                pruner.prune_below(h(floor)).await.unwrap();
            }
        };
        tokio::join!(write, prune);
        let floor = *pruner.bounds().await.unwrap().floor;
        assert_eq!(floor, 100);
        let (before, after): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE height < 100), count(*) FILTER (WHERE height >= 100)
               FROM chain_items",
        )
        .fetch_one(&pruner.pool)
        .await
        .unwrap();
        assert_eq!((before, after), (0, 100));
    }

    /// A lost listener connection counts as a change.
    ///
    /// Writes announced while the connection is down are missed.
    #[tokio::test]
    async fn a_lost_listener_connection_is_a_change() {
        let db = TmpPostgres::init().await;
        let backend = backend(&db).await;
        let mut changes = backend.changes();
        changes.borrow_and_update();

        sqlx::query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE query LIKE 'LISTEN%' AND pid <> pg_backend_pid()",
        )
        .execute(&backend.pool)
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), changes.changed())
            .await
            .expect("the lost connection is a change")
            .unwrap();
    }

    /// Heights past what a `BIGINT` holds find nothing, rather than fail.
    #[tokio::test]
    async fn heights_past_the_stored_range_find_nothing() {
        let db = TmpPostgres::init().await;
        let backend = backend(&db).await;
        backend
            .put(h(0), Some(row(0, 0)), Vec::new())
            .await
            .unwrap();
        let past = h(u64::MAX);
        assert_eq!(backend.read(past, &Part::ALL).await.unwrap(), None);
        for what in [Missing::Item, Missing::Part(Part::VidCommon)] {
            let missing = backend.missing(what, past..past, 10, Order::OldestFirst);
            assert!(missing.await.unwrap().is_empty());
        }
        assert_eq!(
            backend.totals(h(0)..=h(u64::MAX), None).await.unwrap(),
            RangeTotals::default()
        );
    }

    /// The index is kept as given, so that a migration can rebuild its tables.
    #[tokio::test]
    async fn the_index_is_kept_as_given() {
        let db = TmpPostgres::init().await;
        let backend = backend(&db).await;
        let (part, given) = index(b"ab", &[(7, 2, 9)]);
        backend
            .put(h(0), Some(row(0, 0)), vec![(part, given.clone())])
            .await
            .unwrap();
        let kept: Vec<u8> = sqlx::query_scalar("SELECT data FROM chain_parts WHERE part = $1")
            .bind(id(Part::Index))
            .fetch_one(&backend.pool)
            .await
            .unwrap();
        assert_eq!(kept, given);
        let read = backend.read(h(0), &[Part::Index]).await.unwrap();
        assert_eq!(
            read,
            Some((row(0, 0).item, vec![(Part::Index, Bytes::new())]))
        );
    }

    /// The complete height of `kind`, once a search has advanced it.
    async fn complete(backend: &Postgres, kind: i16) -> sqlx::Result<i64> {
        let what = match Part::ALL.into_iter().find(|part| id(*part) == kind) {
            Some(part) => Missing::Part(part),
            None => Missing::Item,
        };
        let missing = backend.missing(what, h(0)..h(1), 1, Order::OldestFirst);
        missing.await.unwrap();
        sqlx::query_scalar("SELECT height FROM chain_complete WHERE kind = $1")
            .bind(kind)
            .fetch_one(&backend.pool)
            .await
    }
}
