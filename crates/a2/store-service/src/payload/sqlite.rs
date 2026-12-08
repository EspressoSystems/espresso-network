//! Payload records in SQLite, for a deployment in one process.
//!
//! Times of use are the database's, as in Postgres. An expiry deletes the payload's object while
//! touches of the payload wait, as the row lock does in Postgres. SQLite has no row locks, and its
//! write lock would hold up every write of the store while the object store deletes, so a lock of
//! this process per payload orders them instead: only this process uses the database.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use hotshot_types::data::{BlockNumber, VidCommitment};
use sqlx::SqlitePool;
use store_api::encoding::{decode, encode};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::records::{PayloadRecord, Records};

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "payload_migrations";

/// The migrations of the tables, in order.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../../migrations/sqlite/payload/V1__init.sql"),
)];

/// The current time of the database, in seconds since the Unix epoch.
const NOW: &str = "CAST(strftime('%s', 'now') AS INTEGER)";

pub(crate) struct Sqlite {
    pool: SqlitePool,
    locks: Locks,
}

impl Sqlite {
    /// The records in the tables `payload_*` of the database of `pool`.
    pub(crate) async fn new(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate_sqlite(&pool, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self {
            pool,
            locks: Locks::default(),
        })
    }

    /// [`Records::touch`], with the lock of `commitment` held.
    async fn touch_locked(
        &self,
        commitment: &VidCommitment,
        update: &PayloadRecord,
    ) -> anyhow::Result<()> {
        let info = update.info.as_ref().map(encode).transpose()?;
        let index = update.index.as_ref().map(encode).transpose()?;
        sqlx::query(&format!(
            "INSERT INTO payload_records (commitment, used, info, payload_index, stored)
             VALUES ($1, {NOW}, $2, $3, $4)
             ON CONFLICT (commitment) DO UPDATE SET
               used = max(payload_records.used, excluded.used),
               info = COALESCE(payload_records.info, excluded.info),
               payload_index = COALESCE(payload_records.payload_index, excluded.payload_index),
               stored = payload_records.stored OR excluded.stored"
        ))
        .bind(commitment.to_string())
        .bind(info.as_deref())
        .bind(index.as_deref())
        .bind(update.stored)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl Records for Sqlite {
    async fn touch(
        &self,
        commitment: &VidCommitment,
        update: &PayloadRecord,
    ) -> anyhow::Result<()> {
        let _locked = self.locks.lock(*commitment).await;
        self.touch_locked(commitment, update).await
    }

    async fn record(&self, commitment: &VidCommitment) -> anyhow::Result<Option<PayloadRecord>> {
        let row: Option<(Option<Vec<u8>>, Option<Vec<u8>>, bool)> = sqlx::query_as(
            "SELECT info, payload_index, stored FROM payload_records WHERE commitment = $1",
        )
        .bind(commitment.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some((info, index, stored)) = row else {
            return Ok(None);
        };
        Ok(Some(PayloadRecord {
            info: info.as_deref().map(decode).transpose()?,
            index: index.as_deref().map(decode).transpose()?,
            stored,
        }))
    }

    async fn wait(&self, commitment: &VidCommitment, height: BlockNumber) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO payload_waiting (commitment, height) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(commitment.to_string())
        .bind(i64::try_from(*height)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn waiting(&self, commitment: &VidCommitment) -> anyhow::Result<Vec<BlockNumber>> {
        let heights: Vec<i64> =
            sqlx::query_scalar("SELECT height FROM payload_waiting WHERE commitment = $1")
                .bind(commitment.to_string())
                .fetch_all(&self.pool)
                .await?;
        heights
            .into_iter()
            .map(|height| Ok(BlockNumber::new(u64::try_from(height)?)))
            .collect()
    }

    async fn unwait(
        &self,
        commitment: &VidCommitment,
        heights: &[BlockNumber],
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        for height in heights {
            sqlx::query("DELETE FROM payload_waiting WHERE commitment = $1 AND height = $2")
                .bind(commitment.to_string())
                .bind(i64::try_from(**height)?)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn unwait_below(&self, height: BlockNumber) -> anyhow::Result<()> {
        let height = i64::try_from(*height).unwrap_or(i64::MAX);
        sqlx::query("DELETE FROM payload_waiting WHERE height < $1")
            .bind(height)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn unindexed(
        &self,
        after: Option<&VidCommitment>,
        limit: usize,
    ) -> anyhow::Result<Vec<(VidCommitment, BlockNumber)>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT r.commitment, min(w.height)
               FROM payload_records r JOIN payload_waiting w ON w.commitment = r.commitment
              WHERE r.stored AND r.payload_index IS NULL
                AND ($1 IS NULL OR r.commitment > $1)
              GROUP BY r.commitment
              ORDER BY r.commitment
              LIMIT $2",
        )
        .bind(after.map(ToString::to_string))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(commitment, height)| {
                Ok((
                    commitment.parse()?,
                    BlockNumber::new(u64::try_from(height)?),
                ))
            })
            .collect()
    }

    async fn unused(&self, time: u64, limit: usize) -> anyhow::Result<Vec<VidCommitment>> {
        let commitments: Vec<String> = sqlx::query_scalar(
            "SELECT commitment FROM payload_records WHERE used < $1 ORDER BY used LIMIT $2",
        )
        .bind(i64::try_from(time).unwrap_or(i64::MAX))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        commitments
            .iter()
            .map(|commitment| Ok(commitment.parse()?))
            .collect()
    }

    async fn expire(
        &self,
        commitment: &VidCommitment,
        time: u64,
        delete: BoxFuture<'_, anyhow::Result<bool>>,
    ) -> anyhow::Result<bool> {
        let _locked = self.locks.lock(*commitment).await;
        let key = commitment.to_string();
        let unused: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM payload_records WHERE commitment = $1 AND used < $2")
                .bind(&key)
                .bind(i64::try_from(time).unwrap_or(i64::MAX))
                .fetch_optional(&self.pool)
                .await?;
        if unused.is_none() {
            return Ok(false);
        }
        if !delete.await? {
            self.touch_locked(commitment, &PayloadRecord::default())
                .await?;
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        for sql in [
            "DELETE FROM payload_records WHERE commitment = $1",
            "DELETE FROM payload_waiting WHERE commitment = $1",
        ] {
            sqlx::query(sql).bind(&key).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

/// A lock of this process for each payload that a touch or an expiry holds.
#[derive(Default)]
struct Locks {
    held: Mutex<HashMap<VidCommitment, Arc<AsyncMutex<()>>>>,
}

impl Locks {
    /// Waits for the lock of `commitment`, which is held until the guard drops.
    async fn lock(&self, commitment: VidCommitment) -> Locked<'_> {
        let lock = self
            .held
            .lock()
            .unwrap()
            .entry(commitment)
            .or_default()
            .clone();
        // Made before the wait, so that a wait that is cancelled forgets the payload too.
        let mut locked = Locked {
            locks: self,
            commitment,
            lock: Some(lock.clone()),
            guard: None,
        };
        locked.guard = Some(lock.lock_owned().await);
        locked
    }
}

/// The lock of a payload, which forgets the payload once no one holds or waits for it.
struct Locked<'a> {
    locks: &'a Locks,
    commitment: VidCommitment,
    lock: Option<Arc<AsyncMutex<()>>>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.lock.take());
        let mut held = self.locks.held.lock().unwrap();
        // Each holder and waiter has a reference of its own, and the map one.
        if held
            .get(&self.commitment)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            held.remove(&self.commitment);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::sqlite::tmp_pool;

    #[tokio::test]
    async fn conforms() {
        let dir = tempfile::tempdir().unwrap();
        let mut n = 0;
        super::super::conformance::conformance(|| {
            n += 1;
            let path = dir.path().join(format!("payload-{n}.db"));
            async move { Sqlite::new(tmp_pool(&path).await).await.unwrap() }
        })
        .await;
    }

    /// A touch waits for an expiry under way, and then records the payload anew.
    #[tokio::test]
    async fn a_touch_waits_for_an_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let records = Sqlite::new(tmp_pool(&dir.path().join("p.db")).await)
            .await
            .unwrap();
        let commitment = crate::chain::conformance::payload_commitment(1);
        records
            .touch(&commitment, &PayloadRecord::default())
            .await
            .unwrap();
        let (deleting, deleted) = tokio::sync::oneshot::channel::<()>();
        let expiry = records.expire(
            &commitment,
            u64::MAX,
            Box::pin(async move {
                deleted.await.unwrap();
                Ok(true)
            }),
        );
        let info = PayloadRecord {
            info: Some(store_api::PayloadInfo {
                blake3: [1; 32],
                size: 1,
                num_transactions: 0,
            }),
            ..Default::default()
        };
        let wait = || tokio::time::sleep(Duration::from_millis(200));
        let (expired, (touched, _)) = tokio::join!(expiry, async {
            // The expiry holds the payload now. Had the touch not waited for it, the expiry would
            // delete what the touch wrote.
            wait().await;
            tokio::join!(records.touch(&commitment, &info), async {
                wait().await;
                let _ = deleting.send(());
            })
        });
        assert!(expired.unwrap());
        touched.unwrap();
        assert_eq!(records.record(&commitment).await.unwrap(), Some(info));
        assert!(records.locks.held.lock().unwrap().is_empty());
    }

    /// A wait for a lock that is given up after the holder let go forgets the payload.
    #[tokio::test]
    async fn a_cancelled_wait_leaves_no_lock_behind() {
        use futures::FutureExt;

        let locks = Locks::default();
        let commitment = crate::chain::conformance::payload_commitment(1);
        let held = locks.lock(commitment).await;
        let mut waiting = Box::pin(locks.lock(commitment));
        assert!((&mut waiting).now_or_never().is_none(), "the lock is held");
        drop(held);
        drop(waiting);
        assert!(locks.held.lock().unwrap().is_empty());
    }
}
