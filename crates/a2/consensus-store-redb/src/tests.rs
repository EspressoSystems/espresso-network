use consensus_store::{
    Batch, Snapshot, Store, Table,
    conformance::{self, big},
};
use tempfile::TempDir;

use crate::RedbStore;

#[test]
fn conformance() {
    let mut dirs = Vec::new();
    conformance::run(|| {
        let dir = TempDir::new().unwrap();
        let store = RedbStore::open(store_path(&dir)).unwrap();
        dirs.push(dir);
        store
    });
}

#[test]
fn reopen_keeps_data() {
    let dir = TempDir::new().unwrap();
    let t = table();
    {
        let store = RedbStore::open(store_path(&dir)).unwrap();
        store
            .apply(
                Batch::new()
                    .put(&t, "small", "s")
                    .put(&t, "large", big(1 << 20, 1)),
            )
            .unwrap();
    }
    let store = RedbStore::open(store_path(&dir)).unwrap();
    store.apply(Batch::new().put(&t, "more", "m")).unwrap();
    let snap = store.snapshot().unwrap();
    assert_eq!(get(&snap, &t, "small").as_deref(), Some(&b"s"[..]));
    assert_eq!(get(&snap, &t, "large"), Some(big(1 << 20, 1)));
    assert_eq!(get(&snap, &t, "more").as_deref(), Some(&b"m"[..]));
}

/// Deleting rows never deletes a table; only dropping it does.
#[test]
fn only_drop_table_deletes_a_table() {
    let dir = TempDir::new().unwrap();
    let t = table();
    let store = RedbStore::open(store_path(&dir)).unwrap();
    store
        .apply(Batch::new().put(&t, "a", "1").delete(&t, "a"))
        .unwrap();
    assert_eq!(table_names(&store), ["t"]);

    store.apply(Batch::new().drop_table(&t)).unwrap();
    assert!(table_names(&store).is_empty());
}

#[test]
fn open_requires_the_directory() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("missing").join("store.redb");
    assert!(RedbStore::open(&path).is_err());
    assert!(!path.parent().unwrap().exists());
}

fn store_path(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("store.redb")
}

fn table_names(store: &RedbStore) -> Vec<String> {
    redb::ReadableDatabase::begin_read(&store.db)
        .unwrap()
        .list_tables()
        .unwrap()
        .map(|h| redb::TableHandle::name(&h).to_owned())
        .collect()
}

fn table() -> Table {
    Table::new("t").unwrap()
}

fn get(snap: &impl Snapshot, t: &Table, k: &str) -> Option<bytes::Bytes> {
    snap.get(t, k.as_bytes())
        .unwrap()
        .map(|v| bytes::Bytes::copy_from_slice(v.as_ref()))
}
