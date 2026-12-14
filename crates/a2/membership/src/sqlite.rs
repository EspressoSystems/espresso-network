//! Membership in SQLite, in tables of its own, for a deployment in one process.
//!
//! The tables are laid out as in Postgres. Refinery migrations create and change them, and record
//! what they did in `membership_migrations`. One process uses the database: every write begins
//! with the database's write lock, so that what a write reads stays as it read it until the write
//! commits.

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use consensus_store::key;
use espresso_types::v0_3::EventKey;
use hotshot_types::data::EpochNumber;
use sqlx::{Row as _, Sqlite as Lite, SqliteConnection, SqlitePool, Transaction};

use crate::{
    sql::{CHECKPOINT, CHECKPOINT_EPOCH, EVENTS_UNTIL, code, int, last_before, start, uint},
    store::{Backend, Part, Write},
};

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "membership_migrations";

/// The migrations of the tables, in order.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../migrations/sqlite/V1__init.sql"),
)];

pub(crate) struct Sqlite {
    pool: SqlitePool,
}

impl Sqlite {
    /// Membership in the database of `pool`, after the [`MIGRATIONS`] it lacks.
    pub(crate) async fn new(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate_sqlite(&pool, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Backend for Sqlite {
    async fn get(&self, part: Part, epoch: EpochNumber) -> anyhow::Result<Option<Bytes>> {
        let mut conn = self.pool.acquire().await?;
        get(&mut conn, part, epoch).await
    }

    async fn epochs(
        &self,
        part: Part,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<EpochNumber>> {
        let Some(last) = last_before(before) else {
            return Ok(Vec::new());
        };
        sqlx::query(
            "SELECT epoch FROM membership_epochs WHERE part = $1 AND epoch <= $2
             ORDER BY epoch DESC LIMIT $3",
        )
        .bind(code(part))
        .bind(last)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| Ok(EpochNumber::new(uint(row.get(0))?)))
        .collect()
    }

    async fn values(
        &self,
        part: Part,
        before: Option<EpochNumber>,
        limit: usize,
    ) -> anyhow::Result<Vec<(EpochNumber, Bytes)>> {
        let Some(last) = last_before(before) else {
            return Ok(Vec::new());
        };
        sqlx::query(
            "SELECT epoch, value FROM membership_epochs WHERE part = $1 AND epoch <= $2
             ORDER BY epoch DESC LIMIT $3",
        )
        .bind(code(part))
        .bind(last)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let epoch = EpochNumber::new(uint(row.get(0))?);
            Ok((epoch, Bytes::from(row.get::<Vec<u8>, _>(1))))
        })
        .collect()
    }

    async fn events(
        &self,
        from: EventKey,
        to: u64,
        limit: usize,
    ) -> anyhow::Result<(Option<u64>, Vec<(EventKey, Bytes)>)> {
        // A read transaction sees the database as of its first read.
        let mut txn = self.pool.begin().await?;
        let Some(until) = events_until(&mut txn).await? else {
            return Ok((None, Vec::new()));
        };
        let Some((block, index)) = start(from) else {
            return Ok((Some(until), Vec::new()));
        };
        let events = sqlx::query(
            "SELECT l1_block, log_index, event FROM membership_events
             WHERE (l1_block, log_index) >= ($1, $2) AND l1_block <= $3
             ORDER BY l1_block, log_index LIMIT $4",
        )
        .bind(block)
        .bind(index)
        // Every stored block fits an `INTEGER`.
        .bind(i64::try_from(until.min(to)).unwrap_or(i64::MAX))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&mut *txn)
        .await?
        .into_iter()
        .map(|row| {
            let key = (uint(row.get(0))?, uint(row.get(1))?);
            Ok((key, Bytes::from(row.get::<Vec<u8>, _>(2))))
        })
        .collect::<anyhow::Result<_>>()?;
        txn.commit().await?;
        Ok((Some(until), events))
    }

    async fn checkpoint(&self) -> anyhow::Result<Option<(EpochNumber, Bytes)>> {
        // Both reads see the database as of the first.
        let mut txn = self.pool.begin().await?;
        let Some(epoch) = checkpoint_epoch(&mut txn).await? else {
            return Ok(None);
        };
        let value = meta(&mut txn, CHECKPOINT)
            .await?
            .context("checkpoint missing")?;
        txn.commit().await?;
        Ok(Some((epoch, value.into())))
    }

    async fn write(&self, writes: Vec<Write>) -> anyhow::Result<()> {
        let mut txn = locked(&self.pool).await?;
        for write in writes {
            match write {
                Write::Put(part, epoch, value) => put(&mut txn, part, epoch, &value).await?,
                Write::Stake(epoch, stake) => {
                    let stored = get(&mut txn, Part::Stake, epoch).await?;
                    let value = Write::stake_value(epoch, stored.as_deref(), stake)?;
                    put(&mut txn, Part::Stake, epoch, &value).await?;
                },
                Write::DrbInput(input) => {
                    let epoch = EpochNumber::new(input.epoch);
                    let stored = get(&mut txn, Part::DrbInput, epoch).await?;
                    let value = Write::drb_input_value(stored.as_deref(), &input)?;
                    put(&mut txn, Part::DrbInput, epoch, &value).await?;
                },
                Write::ForgetBefore(epoch) => {
                    sqlx::query("DELETE FROM membership_epochs WHERE epoch < $1")
                        .bind(int(*epoch)?)
                        .execute(&mut *txn)
                        .await?;
                },
                Write::Clear(part) => {
                    sqlx::query("DELETE FROM membership_epochs WHERE part = $1")
                        .bind(code(part))
                        .execute(&mut *txn)
                        .await?;
                },
                Write::Events { events, until } => {
                    if events_until(&mut txn).await? > Some(until) {
                        continue;
                    }
                    // A later event of the same key replaces an earlier one.
                    for ((block, index), event) in events {
                        sqlx::query(
                            "INSERT INTO membership_events (l1_block, log_index, event)
                             VALUES ($1, $2, $3)
                             ON CONFLICT (l1_block, log_index) DO UPDATE SET event = \
                             excluded.event",
                        )
                        .bind(int(block)?)
                        .bind(int(index)?)
                        .bind(event.as_ref())
                        .execute(&mut *txn)
                        .await?;
                    }
                    sqlx::query(
                        "INSERT INTO membership_meta (key, value) VALUES ($1, $2)
                         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    )
                    .bind(EVENTS_UNTIL)
                    .bind(key::u64(until).as_slice())
                    .execute(&mut *txn)
                    .await?;
                },
                Write::Checkpoint {
                    expected,
                    epoch,
                    l1_block,
                    value,
                } => {
                    Write::check_checkpoint(expected, checkpoint_epoch(&mut txn).await?)?;
                    put_meta(&mut txn, CHECKPOINT_EPOCH, &key::u64(*epoch)).await?;
                    put_meta(&mut txn, CHECKPOINT, &value).await?;
                    // Every stored block fits a 64-bit integer.
                    sqlx::query("DELETE FROM membership_events WHERE l1_block <= $1")
                        .bind(i64::try_from(l1_block).unwrap_or(i64::MAX))
                        .execute(&mut *txn)
                        .await?;
                },
                Write::ClearEvents => {
                    sqlx::query("DELETE FROM membership_events")
                        .execute(&mut *txn)
                        .await?;
                    sqlx::query("DELETE FROM membership_meta WHERE key IN ($1, $2, $3)")
                        .bind(EVENTS_UNTIL)
                        .bind(CHECKPOINT_EPOCH)
                        .bind(CHECKPOINT)
                        .execute(&mut *txn)
                        .await?;
                },
            }
        }
        txn.commit().await?;
        Ok(())
    }
}

/// A transaction holding the database's write lock until it ends.
///
/// A transaction that only reads at first takes the lock at its first write, and fails if another
/// one took it in between; taking it at the start makes writes wait for each other instead.
async fn locked(pool: &SqlitePool) -> anyhow::Result<Transaction<'static, Lite>> {
    Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
}

async fn get(
    conn: &mut SqliteConnection,
    part: Part,
    epoch: EpochNumber,
) -> anyhow::Result<Option<Bytes>> {
    // Every stored epoch fits an `INTEGER`.
    let Ok(epoch) = i64::try_from(*epoch) else {
        return Ok(None);
    };
    let row = sqlx::query("SELECT value FROM membership_epochs WHERE part = $1 AND epoch = $2")
        .bind(code(part))
        .bind(epoch)
        .fetch_optional(conn)
        .await?;
    Ok(row.map(|row| Bytes::from(row.get::<Vec<u8>, _>(0))))
}

async fn put(
    conn: &mut SqliteConnection,
    part: Part,
    epoch: EpochNumber,
    value: &[u8],
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO membership_epochs (part, epoch, value) VALUES ($1, $2, $3)
         ON CONFLICT (part, epoch) DO UPDATE SET value = excluded.value",
    )
    .bind(code(part))
    .bind(int(*epoch)?)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

/// The value of `key` in `membership_meta`.
async fn meta(conn: &mut SqliteConnection, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let row = sqlx::query("SELECT value FROM membership_meta WHERE key = $1")
        .bind(key)
        .fetch_optional(conn)
        .await?;
    Ok(row.map(|row| row.get(0)))
}

async fn put_meta(conn: &mut SqliteConnection, key: &str, value: &[u8]) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO membership_meta (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

/// The epoch of the stored checkpoint.
async fn checkpoint_epoch(conn: &mut SqliteConnection) -> anyhow::Result<Option<EpochNumber>> {
    meta(conn, CHECKPOINT_EPOCH)
        .await?
        .map(|value| {
            let epoch = key::decode_u64(&value).context("malformed checkpoint epoch")?;
            Ok(EpochNumber::new(epoch))
        })
        .transpose()
}

/// The L1 block up to which every event is stored.
async fn events_until(conn: &mut SqliteConnection) -> anyhow::Result<Option<u64>> {
    let row = sqlx::query("SELECT value FROM membership_meta WHERE key = $1")
        .bind(EVENTS_UNTIL)
        .fetch_optional(conn)
        .await?;
    row.map(|row| key::decode_u64(&row.get::<Vec<u8>, _>(0)).context("malformed event mark"))
        .transpose()
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use espresso_types::traits::MembershipPersistence;
    use hotshot_types::traits::signature_key::SchemeId;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};

    use super::*;
    use crate::MembershipStore;

    /// A pool of the database file `path`, as a deployment opens it.
    async fn pool(path: &Path) -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(30));
        SqlitePool::connect_with(options).await.unwrap()
    }

    #[tokio::test]
    async fn conforms() {
        let dir = tempfile::tempdir().unwrap();
        let mut n = 0;
        crate::store::tests::conformance(|| {
            n += 1;
            let path = dir.path().join(format!("membership-{n}.db"));
            async move { MembershipStore::sqlite(pool(&path).await).await.unwrap() }
        })
        .await;
    }

    /// Opening the store again keeps what it holds, and it keeps every epoch.
    #[tokio::test]
    async fn reopening_keeps_the_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("membership.db");
        let first = MembershipStore::sqlite(pool(&path).await).await.unwrap();
        assert_eq!(first.retained, None);
        first
            .store_stake(
                EpochNumber::new(3),
                Default::default(),
                None,
                None,
                SchemeId::Bls,
            )
            .await
            .unwrap();
        first.store_events(10, Vec::new()).await.unwrap();
        drop(first);

        let second = MembershipStore::sqlite(pool(&path).await).await.unwrap();
        let stake = second.load_stake(EpochNumber::new(3)).await.unwrap();
        assert!(stake.is_some());
        second.store_events(5, Vec::new()).await.unwrap();
        assert_eq!(second.events((0, 0), 20, 10).await.unwrap().until, Some(10));
    }

    /// Writes that read what they replace, from many connections at once, all land.
    #[tokio::test]
    async fn concurrent_writes_all_land() {
        let dir = tempfile::tempdir().unwrap();
        let store = MembershipStore::sqlite(pool(&dir.path().join("m.db")).await)
            .await
            .unwrap();
        let writes = (1..=16u64).map(|epoch| {
            let store = store.clone();
            async move {
                let epoch = EpochNumber::new(epoch);
                store
                    .store_stake(epoch, Default::default(), None, None, SchemeId::Bls)
                    .await
            }
        });
        for written in futures::future::join_all(writes).await {
            written.unwrap();
        }
        let epochs = store.stored_stake_epochs().await.unwrap();
        assert_eq!(epochs.len(), 16);
    }

    /// A database with a migration this binary does not know is refused.
    #[tokio::test]
    async fn refuses_a_database_from_a_newer_binary() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(&dir.path().join("membership.db")).await;
        Sqlite::new(pool.clone()).await.unwrap();
        sqlx::query(&format!(
            "INSERT INTO {MIGRATIONS_TABLE} (version, name, applied_on, checksum)
             VALUES (999999, 'newer', '2026-12-07T00:00:00Z', '0')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let err = Sqlite::new(pool).await.err().expect("refused");
        assert!(format!("{err:#}").contains("missing"), "{err:#}");
    }
}
