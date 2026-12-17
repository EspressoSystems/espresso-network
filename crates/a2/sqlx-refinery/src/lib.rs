//! Refinery migrations over sqlx.
//!
//! They are for the tables of a store in a Postgres database that other stores share, or in a
//! SQLite database of one process (feature `sqlite`).
//!
//! Binaries a release apart share a database while a deployment upgrades, and a binary rolled back
//! by a release runs against the tables its successor migrated. So a migration leaves the database
//! usable by the release before it. Adding a table, or a column that is nullable or has a default,
//! always does. Removing a table or column, rewriting values into a format the earlier release
//! cannot read, or adding a constraint its writes break, waits for a release after the one that
//! stopped depending on the old shape. refinery logs an error for each migration a binary finds in
//! the database but does not know, at every start of a binary older than the database.

use anyhow::ensure;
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
/// included. A database with a migration that `migrations` lacks, from a newer binary, is taken
/// as it is, since every migration leaves the database usable by the release before it.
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

/// Applies the `migrations` that the database of `connection` lacks, recording them in `table`.
///
/// A database with migrations from a newer binary is taken as it is. A database that lacks one
/// of `migrations` but has a later one, as when a release branch numbered a migration after it,
/// is refused, since refinery does not apply a migration earlier than the database's latest.
async fn run<DB>(
    connection: &mut DB::Connection,
    table: &str,
    migrations: &[Migration],
) -> anyhow::Result<()>
where
    DB: Database,
    for<'c> Migrator<'c, DB>: AsyncMigrate + Send,
{
    let mut runner = Runner::new(migrations)
        .set_grouped(true)
        .set_abort_missing(false);
    runner.set_migration_table_name(table);
    let mut migrator = Migrator::<DB>(connection);
    runner.run_async(&mut migrator).await?;
    let applied = runner.get_applied_migrations_async(&mut migrator).await?;
    let skipped: Vec<_> = migrations
        .iter()
        .filter(|migration| !applied.iter().any(|a| a.version() == migration.version()))
        .map(Migration::name)
        .collect();
    ensure!(
        skipped.is_empty(),
        "the database lacks migrations {skipped:?} but has later ones"
    );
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

#[cfg(test)]
mod tests {
    use sqlx::{Connection, SqliteConnection};

    use super::*;

    const TABLE: &str = "test_migrations";

    const FIRST: (&str, &str) = ("V1__first", "CREATE TABLE first (id INTEGER)");

    const SECOND: (&str, &str) = ("V2__second", "CREATE TABLE second (id INTEGER)");

    const THIRD: (&str, &str) = ("V3__third", "CREATE TABLE third (id INTEGER)");

    /// A binary applies the migrations a database lacks.
    #[tokio::test]
    async fn applies_the_migrations_a_database_lacks() {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        migrate_with(&mut connection, &[FIRST]).await;
        migrate_with(&mut connection, &[FIRST, SECOND]).await;
        assert_eq!(applied(&mut connection).await, 2);
        sqlx::query("SELECT id FROM second")
            .fetch_all(&mut connection)
            .await
            .unwrap();
    }

    /// A binary a release behind uses a database that its successor migrated further, and
    /// applies nothing.
    #[tokio::test]
    async fn uses_a_database_a_newer_binary_migrated() {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        migrate_with(&mut connection, &[FIRST, SECOND]).await;
        migrate_with(&mut connection, &[FIRST]).await;
        assert_eq!(applied(&mut connection).await, 2);
    }

    /// A database that lacks a migration but has a later one is refused, since the migration
    /// would never be applied.
    #[tokio::test]
    async fn refuses_a_database_with_a_later_migration_than_one_it_lacks() {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        migrate_with(&mut connection, &[FIRST, THIRD]).await;
        let migrations = parse(&[FIRST, SECOND, THIRD]).unwrap();
        let err = run::<sqlx::Sqlite>(&mut connection, TABLE, &migrations)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("second"), "{err:#}");
    }

    async fn migrate_with(connection: &mut SqliteConnection, migrations: &[(&str, &str)]) {
        run::<sqlx::Sqlite>(connection, TABLE, &parse(migrations).unwrap())
            .await
            .unwrap();
    }

    /// How many migrations the database records as applied.
    async fn applied(connection: &mut SqliteConnection) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {TABLE}"))
            .fetch_one(connection)
            .await
            .unwrap()
    }
}
