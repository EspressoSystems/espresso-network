//! The state after the newest heights in SQLite, for a deployment in one process.

use async_trait::async_trait;
use bytes::Bytes;
use sqlx::SqlitePool;

use super::{Backend, RowWrite};

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "state_migrations";

/// The migrations of the tables, in order.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../../migrations/sqlite/state/V1__init.sql"),
)];

#[derive(Debug)]
pub(super) struct Sqlite {
    pool: SqlitePool,
}

impl Sqlite {
    /// The store in the tables `state_*` of the database of `pool`.
    pub(super) async fn new(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate_sqlite(&pool, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

/// `n` as a key, the largest key if it is larger, which no stored key reaches.
fn key(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[async_trait]
impl Backend for Sqlite {
    async fn row(&self, height: u64) -> anyhow::Result<Option<Bytes>> {
        let row: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT row FROM state_rows WHERE height = $1")
                .bind(key(height))
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(Bytes::from))
    }

    async fn newest_row(&self) -> anyhow::Result<Option<(u64, Bytes)>> {
        let row: Option<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT height, row FROM state_rows ORDER BY height DESC LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        match row {
            Some((height, row)) => Ok(Some((u64::try_from(height)?, Bytes::from(row)))),
            None => Ok(None),
        }
    }

    async fn rewards(&self, at: u64) -> anyhow::Result<Option<Bytes>> {
        let balances: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT balances FROM state_rewards WHERE height = $1")
                .bind(key(at))
                .fetch_optional(&self.pool)
                .await?;
        Ok(balances.map(Bytes::from))
    }

    async fn chain_config(&self, commitment: &[u8]) -> anyhow::Result<Option<Bytes>> {
        let config: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT config FROM state_chain_configs WHERE commitment = $1")
                .bind(commitment)
                .fetch_optional(&self.pool)
                .await?;
        Ok(config.map(Bytes::from))
    }

    async fn fee_balances(&self) -> anyhow::Result<Option<Bytes>> {
        let balances: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT balances FROM state_fee_balances")
                .fetch_optional(&self.pool)
                .await?;
        Ok(balances.map(Bytes::from))
    }

    async fn put_row(&self, write: RowWrite) -> anyhow::Result<()> {
        let height = i64::try_from(write.height)?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO state_rows (height, rewards_at, row) VALUES ($1, $2, $3)
             ON CONFLICT (height) DO NOTHING",
        )
        .bind(height)
        .bind(i64::try_from(write.rewards_at)?)
        .bind(&write.row[..])
        .execute(&mut *tx)
        .await?;
        let (commitment, config) = write.config;
        sqlx::query(
            "INSERT INTO state_chain_configs (commitment, config) VALUES ($1, $2)
             ON CONFLICT (commitment) DO NOTHING",
        )
        .bind(&commitment[..])
        .bind(&config[..])
        .execute(&mut *tx)
        .await?;
        if let Some(rewards) = &write.rewards {
            sqlx::query(
                "INSERT INTO state_rewards (height, balances) VALUES ($1, $2)
                 ON CONFLICT (height) DO NOTHING",
            )
            .bind(height)
            .bind(&rewards[..])
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("DELETE FROM state_rows WHERE height < $1")
            .bind(i64::try_from(write.keep_from)?)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM state_rewards
              WHERE height < (SELECT MIN(rewards_at) FROM state_rows)",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn put_chain_config(&self, commitment: Bytes, config: Bytes) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO state_chain_configs (commitment, config) VALUES ($1, $2)
             ON CONFLICT (commitment) DO NOTHING",
        )
        .bind(&commitment[..])
        .bind(&config[..])
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn put_fee_balances(&self, balances: Bytes) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO state_fee_balances (id, balances) VALUES (1, $1)
             ON CONFLICT (id) DO UPDATE SET balances = excluded.balances",
        )
        .bind(&balances[..])
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        sqlite::tmp_pool,
        state::{StateStore, tests::conformance},
    };

    #[tokio::test]
    async fn conforms() {
        let dir = tempfile::tempdir().unwrap();
        let mut n = 0;
        conformance(|| {
            n += 1;
            let path = dir.path().join(format!("state-{n}.db"));
            async move { StateStore::sqlite(tmp_pool(&path).await).await.unwrap() }
        })
        .await;
    }
}
