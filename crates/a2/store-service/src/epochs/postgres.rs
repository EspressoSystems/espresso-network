//! Stake tables and service records in Postgres, which several processes can share.

use async_trait::async_trait;
use bytes::Bytes;
use sqlx::PgPool;

use super::{Backend, merge};

/// The advisory lock that orders the migrations of processes that start together.
///
/// It is `epochs` in ASCII, in the space of 64-bit keys.
const LOCK: i64 = 0x6570_6f63_6873;

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "epoch_migrations";

/// The migrations of the tables, in order.
///
/// They must stay quick and touch only the schema: they run before the store can be used.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../../migrations/postgres/epochs/V1__init.sql"),
)];

#[derive(Debug)]
pub(super) struct Postgres {
    pool: PgPool,
}

impl Postgres {
    /// The store in the tables `epoch_*` of the database of `pool`.
    ///
    /// This applies the [`MIGRATIONS`] the database lacks. A database with migrations this binary
    /// does not know is refused.
    pub(super) async fn new(pool: PgPool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate(&pool, LOCK, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Backend for Postgres {
    async fn stake_table(&self, epoch: u64) -> anyhow::Result<Option<Bytes>> {
        let table: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT stake_table FROM epoch_stake_tables WHERE epoch = $1")
                .bind(i64::try_from(epoch).unwrap_or(i64::MAX))
                .fetch_optional(&self.pool)
                .await?;
        Ok(table.map(Bytes::from))
    }

    async fn service_records(
        &self,
        epoch: Option<u64>,
    ) -> anyhow::Result<Option<(u64, Vec<Bytes>)>> {
        let epoch = epoch.map(|epoch| i64::try_from(epoch).unwrap_or(i64::MAX));
        let row: Option<(i64, Vec<Vec<u8>>)> = sqlx::query_as(
            "SELECT epoch, records FROM epoch_service_records
              WHERE $1::BIGINT IS NULL OR epoch = $1 ORDER BY epoch DESC LIMIT 1",
        )
        .bind(epoch)
        .fetch_optional(&self.pool)
        .await?;
        let Some((epoch, records)) = row else {
            return Ok(None);
        };
        let records = records.into_iter().map(Bytes::from).collect();
        Ok(Some((u64::try_from(epoch)?, records)))
    }

    async fn put_stake_table(&self, epoch: u64, table: Bytes) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO epoch_stake_tables (epoch, stake_table) VALUES ($1, $2)
             ON CONFLICT (epoch) DO UPDATE SET stake_table = EXCLUDED.stake_table",
        )
        .bind(i64::try_from(epoch)?)
        .bind(&table[..])
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_stake_tables_before(&self, epoch: u64) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM epoch_stake_tables WHERE epoch < $1")
            .bind(i64::try_from(epoch).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn add_service_records(
        &self,
        epoch: u64,
        records: Vec<Bytes>,
        keep_from: u64,
    ) -> anyhow::Result<()> {
        let epoch_key = i64::try_from(epoch)?;
        let mut tx = self.pool.begin().await?;
        // So that there is a row to lock, and writers of the epoch take turns.
        sqlx::query(
            "INSERT INTO epoch_service_records (epoch, records) VALUES ($1, '{}')
             ON CONFLICT (epoch) DO NOTHING",
        )
        .bind(epoch_key)
        .execute(&mut *tx)
        .await?;
        let held: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT records FROM epoch_service_records WHERE epoch = $1 FOR UPDATE",
        )
        .bind(epoch_key)
        .fetch_one(&mut *tx)
        .await?;
        let merged = merge(epoch, held.into_iter().map(Bytes::from).collect(), records);
        if merged.is_empty() {
            sqlx::query("DELETE FROM epoch_service_records WHERE epoch = $1")
                .bind(epoch_key)
                .execute(&mut *tx)
                .await?;
        } else {
            let merged: Vec<&[u8]> = merged.iter().map(|record| &record[..]).collect();
            sqlx::query("UPDATE epoch_service_records SET records = $2 WHERE epoch = $1")
                .bind(epoch_key)
                .bind(&merged)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("DELETE FROM epoch_service_records WHERE epoch < $1")
            .bind(i64::try_from(keep_from)?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use hotshot_types::data::EpochNumber;

    use super::*;
    use crate::{
        epochs::{
            EpochStore,
            tests::{conformance, signed_record},
        },
        tmp_postgres::TmpPostgres,
    };

    #[tokio::test]
    async fn conforms() {
        let db = TmpPostgres::init().await;
        let next = AtomicU32::new(0);
        conformance(|| {
            let n = next.fetch_add(1, Ordering::Relaxed);
            let db = &db;
            async move { EpochStore::postgres(db.fresh_pool(n).await).await.unwrap() }
        })
        .await;
    }

    /// Records of one epoch that several services write at once are all kept.
    #[tokio::test]
    async fn concurrent_writes_of_records_are_joined() {
        let db = TmpPostgres::init().await;
        let store = EpochStore::postgres(db.pool().await).await.unwrap();
        let epoch = EpochNumber::new(2);
        let records: Vec<Bytes> = (0..8)
            .map(|validator| signed_record(2, validator, 1, "api"))
            .collect();
        let writes = records
            .iter()
            .map(|record| store.save_service_records(epoch, vec![record.clone()]));
        for written in futures::future::join_all(writes).await {
            written.unwrap();
        }
        let (_, mut held) = store.service_records(Some(epoch)).await.unwrap().unwrap();
        held.sort();
        let mut expected = records;
        expected.sort();
        assert_eq!(held, expected);
    }
}
