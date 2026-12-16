//! The state after the heights followed, in Postgres, which several processes can share.

use async_trait::async_trait;
use bytes::Bytes;
use sqlx::PgPool;

use super::{Backend, RewardRow, RowWrite};

/// The advisory lock that orders the migrations of processes that start together.
///
/// It is `states` in ASCII, in the space of 64-bit keys.
const LOCK: i64 = 0x7374_6174_6573;

/// The table in which refinery records the migrations applied.
const MIGRATIONS_TABLE: &str = "state_migrations";

/// The migrations of the tables, in order.
///
/// They must stay quick and touch only the schema: they run before the store can be used.
const MIGRATIONS: &[(&str, &str)] = &[(
    "V1__init",
    include_str!("../../migrations/postgres/state/V1__init.sql"),
)];

#[derive(Debug)]
pub(super) struct Postgres {
    pool: PgPool,
}

impl Postgres {
    /// The store in the tables `state_*` of the database of `pool`.
    ///
    /// This applies the [`MIGRATIONS`] the database lacks. A database with migrations this binary
    /// does not know is refused.
    pub(super) async fn new(pool: PgPool) -> anyhow::Result<Self> {
        sqlx_refinery::migrate(&pool, LOCK, MIGRATIONS_TABLE, MIGRATIONS).await?;
        Ok(Self { pool })
    }
}

/// `n` as a key, the largest key if it is larger, which no stored key reaches.
fn key(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[async_trait]
impl Backend for Postgres {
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

    async fn rewards(&self, height: u64) -> anyhow::Result<Option<(Bytes, Vec<Bytes>)>> {
        // One statement, so that a prune does not come between the copy and the changes.
        let rows: Vec<(bool, Vec<u8>)> = sqlx::query_as(
            "WITH copy AS (
                 SELECT height, balances FROM state_reward_balances
                  WHERE height <= $1 ORDER BY height DESC LIMIT 1
             )
             SELECT * FROM (
                 SELECT TRUE AS whole, height, balances AS value FROM copy
                 UNION ALL
                 SELECT FALSE, c.height, c.changes FROM state_reward_changes c, copy
                  WHERE c.height > copy.height AND c.height <= $1
             ) AS rewards
             ORDER BY whole DESC, height",
        )
        .bind(key(height))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|(whole, _, value): (bool, i64, Vec<u8>)| (whole, value))
        .collect();
        let mut rows = rows.into_iter();
        match rows.next() {
            Some((true, all)) => Ok(Some((
                Bytes::from(all),
                rows.map(|(_, changes)| Bytes::from(changes)).collect(),
            ))),
            _ => Ok(None),
        }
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
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO state_rows (height, row) VALUES ($1, $2) ON CONFLICT (height) DO NOTHING",
        )
        .bind(height)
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
        let rewards = match &write.rewards {
            None => None,
            Some(RewardRow::Changes(changes)) => Some((
                "INSERT INTO state_reward_changes (height, changes) VALUES ($1, $2)
                 ON CONFLICT (height) DO NOTHING",
                changes,
            )),
            Some(RewardRow::All(balances)) => Some((
                "INSERT INTO state_reward_balances (height, balances) VALUES ($1, $2)
                 ON CONFLICT (height) DO NOTHING",
                balances,
            )),
        };
        if let Some((insert, value)) = rewards {
            sqlx::query(insert)
                .bind(height)
                .bind(&value[..])
                .execute(&mut *tx)
                .await?;
        }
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
            "INSERT INTO state_fee_balances (balances) VALUES ($1)
             ON CONFLICT (id) DO UPDATE SET balances = EXCLUDED.balances",
        )
        .bind(&balances[..])
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn prune_below(&self, height: u64) -> anyhow::Result<()> {
        let height = key(height);
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM state_rows WHERE height < $1")
            .bind(height)
            .execute(&mut *tx)
            .await?;
        let copy: Option<i64> =
            sqlx::query_scalar("SELECT MAX(height) FROM state_reward_balances WHERE height <= $1")
                .bind(height)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(copy) = copy {
            sqlx::query("DELETE FROM state_reward_balances WHERE height < $1")
                .bind(copy)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM state_reward_changes WHERE height <= $1")
                .bind(copy)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::{
        state::{StateStore, tests::conformance},
        tmp_postgres::TmpPostgres,
    };

    #[tokio::test]
    async fn conforms() {
        let db = TmpPostgres::init().await;
        let next = AtomicU32::new(0);
        conformance(|| {
            let n = next.fetch_add(1, Ordering::Relaxed);
            let db = &db;
            async move { StateStore::postgres(db.fresh_pool(n).await).await.unwrap() }
        })
        .await;
    }
}
