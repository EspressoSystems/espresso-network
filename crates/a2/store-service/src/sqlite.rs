//! The SQLite database of a deployment in one process.
//!
//! The chain, payload, epoch and membership stores can keep their tables in one SQLite database,
//! when consensus, the store and the API service run in one process and no other process uses the
//! database.

use std::{path::Path, time::Duration};

use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};

/// How long a write waits for the writes before it.
///
/// The stores keep each write short, so a write that waits this long is stuck.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// A pool of the SQLite database at `path`, created if it does not exist, as the stores use it.
///
/// Readers do not wait for writers, and a write waits for the writes before it rather than fail.
pub async fn pool(path: &Path) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(BUSY_TIMEOUT);
    Ok(SqlitePool::connect_with(options).await?)
}

/// A pool of a new database at `path`, for tests.
#[cfg(test)]
pub(crate) async fn tmp_pool(path: &Path) -> SqlitePool {
    pool(path).await.expect("opening a SQLite database")
}
