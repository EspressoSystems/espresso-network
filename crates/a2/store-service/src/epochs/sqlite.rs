//! Stake tables and service records in SQLite, for a deployment in one process.

use async_trait::async_trait;
use bytes::Bytes;
use sqlx::{Sqlite as Lite, SqlitePool, Transaction};
use store_api::encoding::{decode, encode};

use super::{Backend, merge};

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "epoch_migrations";

/// The migrations of the tables, in order.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../../migrations/sqlite/epochs/V1__init.sql"),
)];

#[derive(Debug)]
pub(super) struct Sqlite {
    pool: SqlitePool,
}

impl Sqlite {
    /// The store in the tables `epoch_*` of the database of `pool`.
    pub(super) async fn new(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate_sqlite(&pool, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl Backend for Sqlite {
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
        let row: Option<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT epoch, records FROM epoch_service_records
              WHERE $1 IS NULL OR epoch = $1 ORDER BY epoch DESC LIMIT 1",
        )
        .bind(epoch)
        .fetch_optional(&self.pool)
        .await?;
        let Some((epoch, records)) = row else {
            return Ok(None);
        };
        Ok(Some((u64::try_from(epoch)?, decode(&records)?)))
    }

    async fn put_stake_table(&self, epoch: u64, table: Bytes) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO epoch_stake_tables (epoch, stake_table) VALUES ($1, $2)
             ON CONFLICT (epoch) DO UPDATE SET stake_table = excluded.stake_table",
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
        let mut tx = locked(&self.pool).await?;
        let held: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT records FROM epoch_service_records WHERE epoch = $1")
                .bind(epoch_key)
                .fetch_optional(&mut *tx)
                .await?;
        let held: Vec<Bytes> = held.as_deref().map(decode).transpose()?.unwrap_or_default();
        let merged = merge(epoch, held, records);
        if merged.is_empty() {
            sqlx::query("DELETE FROM epoch_service_records WHERE epoch = $1")
                .bind(epoch_key)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "INSERT INTO epoch_service_records (epoch, records) VALUES ($1, $2)
                 ON CONFLICT (epoch) DO UPDATE SET records = excluded.records",
            )
            .bind(epoch_key)
            .bind(&encode(&merged)?[..])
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

/// A transaction holding the database's write lock until it ends, so that the records a merge
/// reads stay as it read them.
async fn locked(pool: &SqlitePool) -> anyhow::Result<Transaction<'static, Lite>> {
    Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
}

#[cfg(test)]
mod tests {
    use hotshot_types::data::EpochNumber;

    use crate::{
        epochs::{
            EpochStore,
            tests::{conformance, signed_record},
        },
        sqlite::tmp_pool,
    };

    #[tokio::test]
    async fn conforms() {
        let dir = tempfile::tempdir().unwrap();
        let mut n = 0;
        conformance(|| {
            n += 1;
            let path = dir.path().join(format!("epochs-{n}.db"));
            async move { EpochStore::sqlite(tmp_pool(&path).await).await.unwrap() }
        })
        .await;
    }

    /// Records of one epoch that many writers add at once are all kept.
    #[tokio::test]
    async fn concurrent_writes_of_records_are_joined() {
        let dir = tempfile::tempdir().unwrap();
        let store = EpochStore::sqlite(tmp_pool(&dir.path().join("e.db")).await)
            .await
            .unwrap();
        let epoch = EpochNumber::new(2);
        let mut records: Vec<_> = (0..8)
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
        records.sort();
        assert_eq!(held, records);
    }
}
