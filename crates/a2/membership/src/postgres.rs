//! Membership in Postgres, in tables of its own.
//!
//! The per-epoch parts share a table with a row per part and epoch, the events are a table with a
//! row per event, and how far the events go a row of the table of single values. Refinery
//! migrations create and change the tables, and record what they did in `membership_migrations`.
//! Several processes may share the tables: every write holds a transaction-level advisory lock, so
//! that what a write reads stays as it read it until the write commits.

use std::collections::BTreeMap;

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use consensus_store::key;
use espresso_types::v0_3::EventKey;
use hotshot_types::data::EpochNumber;
use sqlx::{PgPool, Postgres as Pg, Row as _, Transaction};

use crate::{
    sql::{CHECKPOINT, CHECKPOINT_EPOCH, EVENTS_UNTIL, code, int, last_before, start, uint},
    store::{Backend, Part, Write},
};

/// How many events one statement inserts.
const EVENTS_PER_INSERT: usize = 1000;

/// The advisory lock membership writes and migrations hold.
///
/// It is `membership` in ASCII, in the space of 64-bit keys.
const LOCK: i64 = 0x6d65_6d62_6572_7368;

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "membership_migrations";

/// The migrations of the tables, in order.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../migrations/postgres/V1__init.sql"),
)];

pub(crate) struct Postgres {
    pool: PgPool,
}

impl Postgres {
    /// Membership in the database of `pool`, after the [`MIGRATIONS`] it lacks.
    pub(crate) async fn new(pool: PgPool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate(&pool, LOCK, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Backend for Postgres {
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
        // Both reads see the database as of the first.
        let mut txn = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *txn)
            .await?;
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
        // Every stored block fits a `BIGINT`.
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
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *txn)
            .await?;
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
                    // One row per key: a statement may not update a row twice.
                    let events: BTreeMap<_, _> = events.into_iter().collect();
                    let events: Vec<_> = events.into_iter().collect();
                    for chunk in events.chunks(EVENTS_PER_INSERT) {
                        let mut blocks = Vec::with_capacity(chunk.len());
                        let mut indices = Vec::with_capacity(chunk.len());
                        let mut values = Vec::with_capacity(chunk.len());
                        for ((block, index), event) in chunk {
                            blocks.push(int(*block)?);
                            indices.push(int(*index)?);
                            values.push(event.as_ref());
                        }
                        sqlx::query(
                            "INSERT INTO membership_events (l1_block, log_index, event)
                             SELECT * FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BYTEA[])
                             ON CONFLICT (l1_block, log_index) DO UPDATE SET event = \
                             excluded.event",
                        )
                        .bind(blocks)
                        .bind(indices)
                        .bind(values)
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

/// A transaction holding [`LOCK`] until it ends.
async fn locked(pool: &PgPool) -> anyhow::Result<Transaction<'static, Pg>> {
    let mut txn = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK)
        .execute(&mut *txn)
        .await?;
    Ok(txn)
}

async fn get(
    conn: &mut sqlx::PgConnection,
    part: Part,
    epoch: EpochNumber,
) -> anyhow::Result<Option<Bytes>> {
    // Every stored epoch fits a `BIGINT`.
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
    conn: &mut sqlx::PgConnection,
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
async fn meta(conn: &mut sqlx::PgConnection, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let row = sqlx::query("SELECT value FROM membership_meta WHERE key = $1")
        .bind(key)
        .fetch_optional(conn)
        .await?;
    Ok(row.map(|row| row.get(0)))
}

async fn put_meta(conn: &mut sqlx::PgConnection, key: &str, value: &[u8]) -> anyhow::Result<()> {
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
async fn checkpoint_epoch(conn: &mut sqlx::PgConnection) -> anyhow::Result<Option<EpochNumber>> {
    meta(conn, CHECKPOINT_EPOCH)
        .await?
        .map(|value| {
            let epoch = key::decode_u64(&value).context("malformed checkpoint epoch")?;
            Ok(EpochNumber::new(epoch))
        })
        .transpose()
}

/// The L1 block up to which every event is stored.
async fn events_until(conn: &mut sqlx::PgConnection) -> anyhow::Result<Option<u64>> {
    let row = sqlx::query("SELECT value FROM membership_meta WHERE key = $1")
        .bind(EVENTS_UNTIL)
        .fetch_optional(conn)
        .await?;
    row.map(|row| key::decode_u64(&row.get::<Vec<u8>, _>(0)).context("malformed event mark"))
        .transpose()
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        path::PathBuf,
        process::{Child, Command, Stdio},
        time::Duration,
    };

    use hotshot_types::traits::signature_key::SchemeId;

    use super::*;
    use crate::MembershipStore;

    /// A Postgres server of its own in a temporary directory, removed on drop.
    struct TmpPostgres {
        port: u16,
        data_dir: PathBuf,
        server: Child,
    }

    impl TmpPostgres {
        async fn init() -> Self {
            let port = test_utils::reserve_tcp_port().expect("a free port");
            let data_dir = env::temp_dir().join(format!("membership-postgres-{port}"));
            let _ = std::fs::remove_dir_all(&data_dir);
            let initdb = Command::new("initdb")
                .arg("-D")
                .arg(&data_dir)
                .args(["-U", "postgres", "--auth=trust"])
                .output()
                .expect("initdb runs; is Postgres installed?");
            assert!(
                initdb.status.success(),
                "initdb: {}",
                String::from_utf8_lossy(&initdb.stderr)
            );
            let server = Command::new("postgres")
                .arg("-D")
                .arg(&data_dir)
                .args(["-p", &port.to_string(), "-h", "127.0.0.1", "-k"])
                .arg(&data_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("postgres starts");
            let db = Self {
                port,
                data_dir,
                server,
            };
            for _ in 0..300 {
                if PgPool::connect(&db.url()).await.is_ok() {
                    return db;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("postgres did not start");
        }

        fn url(&self) -> String {
            format!("postgres://postgres@127.0.0.1:{}/postgres", self.port)
        }
    }

    impl Drop for TmpPostgres {
        fn drop(&mut self) {
            let _ = self.server.kill();
            let _ = self.server.wait();
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    /// A store in a new database `membership_{n}` of the server at `port`.
    async fn fresh(port: u16, n: u32) -> MembershipStore {
        let admin = PgPool::connect(&format!("postgres://postgres@127.0.0.1:{port}/postgres"))
            .await
            .unwrap();
        sqlx::query(&format!("CREATE DATABASE membership_{n}"))
            .execute(&admin)
            .await
            .unwrap();
        let url = format!("postgres://postgres@127.0.0.1:{port}/membership_{n}");
        MembershipStore::postgres(PgPool::connect(&url).await.unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn conforms() {
        let db = TmpPostgres::init().await;
        let mut n = 0;
        crate::store::tests::conformance(|| {
            n += 1;
            fresh(db.port, n)
        })
        .await;
    }

    /// Opening the store again keeps what it holds, and events found up to an earlier block do
    /// not move the mark of how far the events go back, though several processes write them.
    #[tokio::test]
    async fn reopening_keeps_the_tables() {
        use espresso_types::traits::MembershipPersistence;

        let db = TmpPostgres::init().await;
        let first = MembershipStore::postgres(PgPool::connect(&db.url()).await.unwrap())
            .await
            .unwrap();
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

        let pool = PgPool::connect(&db.url()).await.unwrap();
        let second = MembershipStore::postgres(pool.clone()).await.unwrap();
        assert!(
            second
                .load_stake(EpochNumber::new(3))
                .await
                .unwrap()
                .is_some()
        );

        second.store_events(5, Vec::new()).await.unwrap();
        assert_eq!(second.events((0, 0), 20, 10).await.unwrap().until, Some(10));
    }

    /// Postgres keeps every epoch: the API services hold the history.
    #[tokio::test]
    async fn keeps_every_epoch() {
        let db = TmpPostgres::init().await;
        let store = MembershipStore::postgres(PgPool::connect(&db.url()).await.unwrap())
            .await
            .unwrap();
        assert_eq!(store.retained, None);
    }

    /// A database with a migration this binary does not know is refused.
    #[tokio::test]
    async fn refuses_a_database_from_a_newer_binary() {
        let db = TmpPostgres::init().await;
        let pool = PgPool::connect(&db.url()).await.unwrap();
        Postgres::new(pool.clone()).await.unwrap();
        sqlx::query(&format!(
            "INSERT INTO {MIGRATIONS_TABLE} (version, name, applied_on, checksum)
             VALUES (999999, 'newer', '2026-12-07T00:00:00Z', '0')"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let err = Postgres::new(pool).await.err().expect("refused");
        assert!(format!("{err:#}").contains("missing"), "{err:#}");
    }

    /// Processes that start together on an empty database all create the tables, or find them.
    #[tokio::test]
    async fn processes_start_together() {
        let db = TmpPostgres::init().await;
        let mut started = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let url = db.url();
            started.spawn(async move {
                let pool = PgPool::connect(&url).await.unwrap();
                Postgres::new(pool).await.map(|_| ())
            });
        }
        while let Some(result) = started.join_next().await {
            result.unwrap().unwrap();
        }
    }
}
