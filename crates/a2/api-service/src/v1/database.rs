//! The v1 `database` module: the tables of the store's database.
//!
//! The tables are the store's, with its names, and leave out the consensus node's key-value store
//! and the object store. a2 has no deferred migrations, so their status is an empty list.

use espresso_api::v1::{
    DatabaseApi,
    database::{MigrationStatus, TableSize},
};

use super::V1;

#[tonic::async_trait]
impl DatabaseApi for V1 {
    /// The tables of the store's database, as the store service lists them.
    async fn get_table_sizes(&self) -> anyhow::Result<Vec<TableSize>> {
        let tables = self.0.reader.store().table_sizes().await?;
        tables
            .into_iter()
            .map(|table| {
                Ok(TableSize {
                    table_name: table.name,
                    row_count: i64::try_from(table.rows)?,
                    total_size_bytes: table.bytes.map(i64::try_from).transpose()?,
                })
            })
            .collect()
    }

    async fn get_migration_status(&self) -> anyhow::Result<Vec<MigrationStatus>> {
        Ok(Vec::new())
    }
}
