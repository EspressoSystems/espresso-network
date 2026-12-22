//! The v1 database routes.

use std::sync::Arc;

use espresso_api::v1::database::{MigrationStatus, TableSize};
use membership::MembershipStore;
use object_store::memory::InMemory;
use store_api::Store;
use store_service::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    payload::{Objects, PayloadStore},
    sqlite,
    state::StateStore,
};

use super::{PREFIXES, caught_up, serve};
use crate::tests::item_at;

/// The tables of a store in one SQLite database are listed under each prefix, every store's, with
/// their rows and no size, and there are no deferred migrations.
#[tokio::test]
async fn lists_the_tables_of_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let pool = sqlite::pool(&dir.path().join("store.db")).await.unwrap();
    let chain = ChainStore::sqlite(pool.clone()).await.unwrap();
    let objects = Objects::new(Arc::new(InMemory::new()), "payloads", None).unwrap();
    let store = LocalStore::new(
        PayloadStore::sqlite(pool.clone(), chain, objects)
            .await
            .unwrap(),
        EpochStore::sqlite(pool.clone()).await.unwrap(),
        MembershipStore::sqlite(pool.clone()).await.unwrap(),
        StateStore::sqlite(pool).await.unwrap(),
    );
    for height in 0..2 {
        let item = item_at(height).await;
        store.save_block(&item, &Default::default()).await.unwrap();
    }
    let base = serve(&store).await;
    caught_up(&base, 2).await;
    for prefix in PREFIXES {
        let url = base.join(&format!("{prefix}database/table-sizes")).unwrap();
        let tables: Vec<TableSize> = reqwest::get(url).await.unwrap().json().await.unwrap();
        let items = tables
            .iter()
            .find(|table| table.table_name == "chain_items");
        let items = items.unwrap_or_else(|| panic!("{prefix}: no chain_items in {tables:?}"));
        assert_eq!(
            (items.row_count, items.total_size_bytes),
            (2, None),
            "{prefix}"
        );
        let names: Vec<_> = tables
            .iter()
            .map(|table| table.table_name.as_str())
            .collect();
        for store in ["epoch_", "membership_", "payload_", "state_"] {
            assert!(
                names.iter().any(|name| name.starts_with(store)),
                "{names:?}"
            );
        }

        let url = base
            .join(&format!("{prefix}database/migration-status"))
            .unwrap();
        let migrations: Vec<MigrationStatus> =
            reqwest::get(url).await.unwrap().json().await.unwrap();
        assert!(migrations.is_empty(), "{prefix}");
    }
}
