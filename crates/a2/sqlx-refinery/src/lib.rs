//! Refinery migrations over sqlx.
//!
//! They are for the tables of a store in a Postgres database that other stores share, or in a
//! SQLite database of one process (feature `sqlite`).

use async_trait::async_trait;
use refinery_core::{
    Migration, Runner,
    traits::r#async::{AsyncMigrate, AsyncQuery, AsyncTransaction},
};
use sqlx::{Connection, Database, Decode, Executor, PgPool, Row, Type, error::BoxDynError};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// Applies the `migrations` that the Postgres database of `pool` lacks, in one transaction.
///
/// A migration is a refinery name, `V{version}__{name}`, and its SQL. `table` records the
/// migrations applied, so that stores sharing a database keep theirs apart. The transaction holds
/// the advisory lock `lock`, which orders the processes that start together. It runs on a
/// connection of the pool, so it sees the database as the pool's other connections do, schema
/// included. A database with a migration that `migrations` lacks is refused, so that a binary does
/// not run against tables a newer one changed.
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
    let migrations = parse(migrations)?;
    // The lock and the migrations end with the transaction, also when it is dropped.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock)
        .execute(&mut *tx)
        .await?;
    run::<sqlx::Postgres>(&mut tx, table, &migrations).await?;
    tx.commit().await?;
    Ok(())
}

/// Applies the `migrations` that the SQLite database of `pool` lacks, in one transaction.
///
/// As [`migrate`], but the transaction holds the database's write lock from its start instead of
/// an advisory lock, so migrations of the pool's connections take turns.
#[cfg(feature = "sqlite")]
pub async fn migrate_sqlite(
    pool: &sqlx::SqlitePool,
    table: &str,
    migrations: &[(&str, &str)],
) -> anyhow::Result<()> {
    let migrations = parse(migrations)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    run::<sqlx::Sqlite>(&mut tx, table, &migrations).await?;
    tx.commit().await?;
    Ok(())
}

fn parse(migrations: &[(&str, &str)]) -> anyhow::Result<Vec<Migration>> {
    let parsed = migrations
        .iter()
        .map(|(name, sql)| Migration::unapplied(name, sql))
        .collect::<Result<_, _>>()?;
    Ok(parsed)
}

async fn run<DB>(
    connection: &mut DB::Connection,
    table: &str,
    migrations: &[Migration],
) -> anyhow::Result<()>
where
    DB: Database,
    for<'c> Migrator<'c, DB>: AsyncMigrate + Send,
{
    Runner::new(migrations)
        .set_grouped(true)
        .set_migration_table_name(table)
        .run_async(&mut Migrator::<DB>(connection))
        .await?;
    Ok(())
}

/// A connection that refinery migrates through.
struct Migrator<'a, DB: Database>(&'a mut DB::Connection);

#[async_trait]
impl<DB> AsyncTransaction for Migrator<'_, DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    type Error = sqlx::Error;

    /// Runs `queries` in a transaction, and counts them.
    async fn execute(&mut self, queries: &[&str]) -> sqlx::Result<usize> {
        let mut tx = self.0.begin().await?;
        for query in queries {
            (&mut *tx).execute(*query).await?;
        }
        tx.commit().await?;
        Ok(queries.len())
    }
}

#[async_trait]
impl<DB> AsyncQuery<Vec<Migration>> for Migrator<'_, DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'r> String: Decode<'r, DB> + Type<DB>,
    for<'r> i32: Decode<'r, DB> + Type<DB>,
    usize: sqlx::ColumnIndex<DB::Row>,
{
    async fn query(&mut self, query: &str) -> sqlx::Result<Vec<Migration>> {
        let mut tx = self.0.begin().await?;
        let rows = (&mut *tx).fetch_all(query).await?;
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
                        .map_err(|err| sqlx::Error::Decode(BoxDynError::from(err)))?,
                ))
            })
            .collect()
    }
}

impl<DB> AsyncMigrate for Migrator<'_, DB>
where
    DB: Database,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'r> String: Decode<'r, DB> + Type<DB>,
    for<'r> i32: Decode<'r, DB> + Type<DB>,
    usize: sqlx::ColumnIndex<DB::Row>,
{
}
