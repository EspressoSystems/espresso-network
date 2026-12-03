//! Checks every [`Store`] must pass.
//!
//! A backend runs them with [`run`], passing a function that opens an empty store.

use std::ops::Bound;

use bytes::Bytes;

use crate::{Batch, KeyRange, Snapshot, Store, Table, key};

/// Runs every check, each on a fresh store from `fresh`. Panics on the first failure.
pub fn run<S: Store>(mut fresh: impl FnMut() -> S) {
    let checks: &[fn(&S)] = &[
        put_get_delete,
        ops_apply_in_order,
        range_bounds,
        delete_range,
        drop_table,
        large_values,
        snapshot_isolation,
        apply_with_reads_the_committed_state,
        apply_with_failing_applies_nothing,
        apply_with_orders_read_modify_writes,
    ];
    for check in checks {
        check(&fresh());
    }
}

/// `len` bytes that depend on `seed`, so that values of equal length differ.
pub fn big(len: usize, seed: u64) -> Bytes {
    (0..len)
        .map(|i| {
            (i as u64)
                .wrapping_mul(31)
                .wrapping_add(seed.wrapping_mul(97)) as u8
        })
        .collect()
}

fn put_get_delete<S: Store>(store: &S) {
    let t = table("t");
    let other = table("other");
    apply(store, Batch::new().put(&t, "a", "1").put(&t, "b", "2"));
    apply(
        store,
        Batch::new()
            .put(&t, "a", "3")
            .delete(&t, "b")
            .delete(&t, "absent"),
    );

    let snap = store.snapshot().unwrap();
    assert_eq!(get(&snap, &t, "a"), Some(bytes("3")));
    assert_eq!(get(&snap, &t, "b"), None);
    assert_eq!(get(&snap, &t, "absent"), None);
    assert_eq!(get(&snap, &other, "a"), None);
    assert!(entries(&snap, &other, &KeyRange::all()).is_empty());
}

fn ops_apply_in_order<S: Store>(store: &S) {
    let t = table("t");
    apply(
        store,
        Batch::new()
            .put(&t, "k", "v1")
            .delete(&t, "k")
            .delete(&t, "j")
            .put(&t, "j", "v")
            .put(&t, "j", "vx"),
    );
    let snap = store.snapshot().unwrap();
    assert_eq!(get(&snap, &t, "k"), None);
    assert_eq!(get(&snap, &t, "j"), Some(bytes("vx")));
}

fn range_bounds<S: Store>(store: &S) {
    let t = table("t");
    let keys: Vec<Bytes> = ["", "a", "a\0", "a\0\0", "b", "bz", "c"]
        .into_iter()
        .map(bytes)
        .collect();
    let mut batch = Batch::new();
    for k in keys.iter().rev() {
        batch.put(&t, k.clone(), k.clone());
    }
    apply(store, &batch);

    let snap = store.snapshot().unwrap();
    for r in sample_ranges() {
        let expected: Vec<_> = keys
            .iter()
            .filter(|k| r.contains(k))
            .map(|k| (k.clone(), k.clone()))
            .collect();
        assert_eq!(entries(&snap, &t, &r), expected, "range {r:?}");
    }
}

fn delete_range<S: Store>(store: &S) {
    let t = table("t");
    for r in sample_ranges() {
        let mut batch = Batch::new();
        batch.drop_table(&t);
        for i in 0..8u64 {
            batch.put(
                &t,
                key::u64(i).to_vec(),
                big(i as usize % 2 * (1 << 20) + 1, i),
            );
        }
        apply(store, &batch);
        apply(store, Batch::new().delete_range(&t, r.clone()));

        let snap = store.snapshot().unwrap();
        let left: Vec<_> = entries(&snap, &t, &KeyRange::all())
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        let expected: Vec<_> = (0..8u64)
            .map(|i| Bytes::from(key::u64(i).to_vec()))
            .filter(|k| !r.contains(k))
            .collect();
        assert_eq!(left, expected, "range {r:?}");
    }
}

fn drop_table<S: Store>(store: &S) {
    let dropped = table("dropped");
    let kept = table("kept");
    apply(
        store,
        Batch::new()
            .put(&dropped, "a", "1")
            .put(&dropped, "b", big(1 << 20, 4))
            .put(&kept, "a", big(1 << 20, 5)),
    );
    apply(
        store,
        Batch::new()
            .drop_table(&dropped)
            .drop_table(&table("never")),
    );

    let snap = store.snapshot().unwrap();
    assert!(entries(&snap, &dropped, &KeyRange::all()).is_empty());
    assert_eq!(get(&snap, &kept, "a"), Some(big(1 << 20, 5)));

    apply(store, Batch::new().put(&dropped, "c", "3"));
    let snap = store.snapshot().unwrap();
    assert_eq!(
        entries(&snap, &dropped, &KeyRange::all()),
        vec![(bytes("c"), bytes("3"))]
    );
}

fn large_values<S: Store>(store: &S) {
    let t = table("t");
    let lens = [0, 1, 64 << 10, 1 << 20, 4 << 20];
    let mut batch = Batch::new();
    for (i, len) in lens.iter().enumerate() {
        batch.put(&t, key::u64(i as u64).to_vec(), big(*len, i as u64));
    }
    apply(store, &batch);

    let snap = store.snapshot().unwrap();
    for (i, len) in lens.iter().enumerate() {
        assert_eq!(
            snap.get(&t, &key::u64(i as u64))
                .unwrap()
                .map(|v| Bytes::copy_from_slice(v.as_ref())),
            Some(big(*len, i as u64)),
            "length {len}"
        );
    }
    let all = entries(&snap, &t, &KeyRange::all());
    assert_eq!(all.len(), lens.len());
    for ((_, v), len) in all.iter().zip(lens) {
        assert_eq!(v.len(), len);
    }
}

fn snapshot_isolation<S: Store>(store: &S) {
    let t = table("t");
    let large = big(1 << 20, 9);
    apply(
        store,
        Batch::new()
            .put(&t, "a", "1")
            .put(&t, "large", large.clone()),
    );
    let before = store.snapshot().unwrap();

    apply(
        store,
        Batch::new()
            .put(&t, "a", "2")
            .delete(&t, "large")
            .put(&t, "c", big(1 << 20, 10)),
    );
    apply(store, Batch::new().drop_table(&t));
    let after = store.snapshot().unwrap();

    assert_eq!(get(&before, &t, "a"), Some(bytes("1")));
    assert_eq!(get(&before, &t, "large"), Some(large.clone()));
    assert_eq!(get(&before, &t, "c"), None);
    assert_eq!(
        entries(&before, &t, &KeyRange::all()),
        vec![(bytes("a"), bytes("1")), (bytes("large"), large)]
    );
    assert!(entries(&after, &t, &KeyRange::all()).is_empty());
}

/// `f` reads what is committed, and its result comes back once its batch is applied.
fn apply_with_reads_the_committed_state<S: Store>(store: &S) {
    let t = table("t");
    apply(store, Batch::new().put(&t, "a", "1"));
    let read = store
        .apply_with(|snap| {
            let a = snap
                .get(&t, b"a")?
                .map(|v| Bytes::copy_from_slice(v.as_ref()));
            let mut batch = Batch::new();
            batch.put(&t, "b", a.clone().unwrap_or_default());
            Ok::<_, S::Error>((batch, a))
        })
        .unwrap();
    assert_eq!(read, Some(bytes("1")));
    assert_eq!(get(&store.snapshot().unwrap(), &t, "b"), Some(bytes("1")));
}

/// An error from `f` applies nothing, and the store goes on.
fn apply_with_failing_applies_nothing<S: Store>(store: &S) {
    let t = table("t");
    let refused =
        store.apply_with(|_| -> Result<(Batch, ()), Refused<S::Error>> { Err(Refused::Build) });
    assert!(matches!(refused, Err(Refused::Build)));
    assert_eq!(get(&store.snapshot().unwrap(), &t, "a"), None);
    apply(store, Batch::new().put(&t, "a", "1"));
    assert_eq!(get(&store.snapshot().unwrap(), &t, "a"), Some(bytes("1")));
}

/// Read-modify-writes from several threads lose no update: no batch is applied between what
/// `f` reads and its own batch.
fn apply_with_orders_read_modify_writes<S: Store>(store: &S) {
    let t = table("t");
    let (threads, increments) = (4, 25);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                for _ in 0..increments {
                    store
                        .apply_with(|snap| {
                            let n = snap
                                .get(&t, b"n")?
                                .and_then(|v| key::decode_u64(v.as_ref()))
                                .unwrap_or(0);
                            let mut batch = Batch::new();
                            batch.put(&t, "n", key::u64(n + 1).to_vec());
                            Ok::<_, S::Error>((batch, ()))
                        })
                        .unwrap();
                }
            });
        }
    });
    let n = get(&store.snapshot().unwrap(), &t, "n").and_then(|v| key::decode_u64(&v));
    assert_eq!(n, Some(threads * increments));
}

/// An error of the store, or a refusal to build a batch.
#[derive(Debug)]
enum Refused<E> {
    #[allow(dead_code)]
    Store(E),
    Build,
}

impl<E> From<E> for Refused<E> {
    fn from(err: E) -> Self {
        Self::Store(err)
    }
}

/// Ranges over the keys used in [`range_bounds`] and [`delete_range`], including empty ones.
fn sample_ranges() -> Vec<KeyRange> {
    let k = |s: &str| Bytes::copy_from_slice(s.as_bytes());
    let n = |i: u64| Bytes::from(key::u64(i).to_vec());
    vec![
        KeyRange::all(),
        KeyRange::starting_at(k("a\0")),
        KeyRange::before(k("b")),
        KeyRange::between(k("a"), k("bz")),
        KeyRange::new(Bound::Excluded(k("a")), Bound::Included(k("b"))),
        KeyRange::new(Bound::Excluded(k("a")), Bound::Excluded(k("a\0"))),
        KeyRange::between(k("c"), k("a")),
        KeyRange::before(Bytes::new()),
        KeyRange::starting_at(n(3)),
        KeyRange::between(n(2), n(6)),
        KeyRange::new(Bound::Included(n(5)), Bound::Included(n(5))),
        KeyRange::between(n(6), n(2)),
    ]
}

fn table(name: &str) -> Table {
    Table::new(name).unwrap()
}

fn bytes(s: &str) -> Bytes {
    Bytes::copy_from_slice(s.as_bytes())
}

fn apply(store: &impl Store, batch: &Batch) {
    store.apply(batch).unwrap();
}

fn get(snap: &impl Snapshot, t: &Table, k: &str) -> Option<Bytes> {
    snap.get(t, k.as_bytes())
        .unwrap()
        .map(|v| Bytes::copy_from_slice(v.as_ref()))
}

fn entries(snap: &impl Snapshot, t: &Table, keys: &KeyRange) -> Vec<(Bytes, Bytes)> {
    snap.range(t, keys)
        .unwrap()
        .map(|entry| {
            let (k, v) = entry.unwrap();
            (
                Bytes::copy_from_slice(k.as_ref()),
                Bytes::copy_from_slice(v.as_ref()),
            )
        })
        .collect()
}
