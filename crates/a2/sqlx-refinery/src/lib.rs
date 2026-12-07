//! Refinery migrations over sqlx.
//!
//! They are for the tables of a store in a Postgres database that other stores share.

use async_trait::async_trait;
use refinery_core::{
    Migration, Runner,
    traits::r#async::{AsyncMigrate, AsyncQuery, AsyncTransaction},
};
use sqlx::{Connection, Executor, PgConnection, PgPool, Row};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// Applies the `migrations` that the database of `pool` lacks, in one transaction.
///
/// A migration is a refinery name, `V{version}__{name}`, and its SQL. `table` records the
/// migrations applied, so that stores sharing a database keep theirs apart. The transaction holds
/// the advisory lock `lock`, which orders the processes that start together. It runs on a
/// connection of the pool, so it sees the database as the pool's other connections do, schema
/// included. A database with a migration that `migrations`
/// lacks is refused, so that a binary does not run against tables a newer one changed.
///
/// # Usage
///
/// Migrations run before a store can be used, so they are meant to be quick and to touch only the
/// schema.
pub async fn migrate(
    pool: &PgPool,
    lock: i64,
    table: &str,
    migrations: &[(&str, &str)],
) -> anyhow::Result<()> {
    let migrations = migrations
        .iter()
        .map(|(name, sql)| Migration::unapplied(name, sql))
        .collect::<Result<Vec<_>, _>>()?;
    // The lock and the migrations end with the transaction, also when it is dropped.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock)
        .execute(&mut *tx)
        .await?;
    Runner::new(&migrations)
        .set_grouped(true)
        .set_migration_table_name(table)
        .run_async(&mut Migrator(&mut tx))
        .await?;
    tx.commit().await?;
    Ok(())
}

/// A connection that refinery migrates through.
struct Migrator<'a>(&'a mut PgConnection);

#[async_trait]
impl AsyncTransaction for Migrator<'_> {
    type Error = sqlx::Error;

    async fn execute(&mut self, queries: &[&str]) -> sqlx::Result<usize> {
        let mut tx = self.0.begin().await?;
        let mut count = 0;
        for query in queries {
            count += tx.execute(*query).await?.rows_affected();
        }
        tx.commit().await?;
        Ok(count as usize)
    }
}

#[async_trait]
impl AsyncQuery<Vec<Migration>> for Migrator<'_> {
    async fn query(&mut self, query: &str) -> sqlx::Result<Vec<Migration>> {
        let mut tx = self.0.begin().await?;
        let rows = tx.fetch_all(query).await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                let applied_on: String = row.try_get(2)?;
                let checksum: String = row.try_get(3)?;
                Ok(Migration::applied(
                    row.try_get(0)?,
                    row.try_get(1)?,
                    OffsetDateTime::parse(&applied_on, &Rfc3339)
                        .map_err(|err| sqlx::Error::Decode(err.into()))?,
                    checksum
                        .parse()
                        .map_err(|err| sqlx::Error::Decode(Box::new(err)))?,
                ))
            })
            .collect()
    }
}

impl AsyncMigrate for Migrator<'_> {}
