//! A benchmark of the path a payload takes into a staging store before the store reports it
//! durable, step by step, with records in SQLite and in Postgres.
//!
//! Run it with
//! `cargo test --release -p store-service --all-features -- --ignored --nocapture store_path`.
//! `STORE_BENCH_SCAN_THREADS` sets the scan threads, 4 by default as on a c8gn.xlarge store host.
//! The staged files and the SQLite database go to a directory in the crate, on the disk the
//! sources are on; the Postgres server runs from the system's temporary directory.

use std::{
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use bytes::Bytes;
use espresso_types::{NamespaceId, NsTable, Payload, Transaction, v0_3::ChainConfig};
use futures::stream;
use hotshot_types::data::VidCommitment;
use url::Url;

use super::{Objects, PayloadStore, Scan, Scanner, records::PayloadRecord};
use crate::{chain::ChainStore, tmp_postgres::TmpPostgres};

/// The payload sizes measured, in MB.
const SIZES_MB: &[usize] = &[20, 50, 100];

/// The transaction sizes measured: the network benchmark's, and small ones.
const TX_SIZES: &[usize] = &[1_000_000, 8 << 10];

/// How the payload comes: in the chunks of the decide log, or at once as in a validator node.
const CHUNKS: &[(&str, usize)] = &[
    ("1MiB", 1 << 20),
    ("4MiB", 4 << 20),
    ("8MiB", 8 << 20),
    ("16MiB", 16 << 20),
    ("whole", usize::MAX),
];

/// How often each case is measured; the median counts.
const ROUNDS: usize = 5;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark; run it on purpose"]
async fn store_path() {
    let threads = std::env::var("STORE_BENCH_SCAN_THREADS")
        .ok()
        .and_then(|threads| threads.parse().ok())
        .unwrap_or(4);
    println!("scan threads {threads}; medians of {ROUNDS} in ms, ms/MB in brackets");
    println!(
        "{:<8} {:>9} {:>6} {:>5} | {:>13} {:>13} {:>13} {:>13}",
        "records", "tx", "chunks", "MB", "hold", "scan", "write", "records"
    );

    let dir = tempfile::Builder::new()
        .prefix(".store-bench")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let pool = crate::sqlite::tmp_pool(&dir.path().join("records.db")).await;
    let chain = ChainStore::sqlite(pool.clone()).await.unwrap();
    let store = PayloadStore::sqlite(pool, chain, objects(dir.path()))
        .await
        .unwrap();
    measure("sqlite", store, threads, dir.path()).await;

    let postgres = TmpPostgres::init().await;
    let pool = postgres.pool().await;
    let chain = ChainStore::postgres(pool.clone()).await.unwrap();
    let store = PayloadStore::postgres(pool, chain, objects(dir.path()))
        .await
        .unwrap();
    measure("postgres", store, threads, dir.path()).await;
}

/// Measures every case on `store`, staging in `dir`, and prints a line for each.
async fn measure(records: &str, store: PayloadStore, threads: usize, dir: &Path) {
    let staging = dir.join(format!("staging-{records}"));
    let store = store.with_scan_threads(threads).unwrap();
    // The uploader does not run, so that only the staging writes take the disk.
    let (store, _uploader) = store.staged(staging.clone()).await.unwrap();
    for &tx in TX_SIZES {
        for &mb in SIZES_MB {
            let (payload, ns_table) = payload(mb, tx);
            for &(chunking, chunk) in CHUNKS {
                let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
                for _ in 0..ROUNDS {
                    let steps = [
                        hold(&store, &payload, &ns_table, chunk).await,
                        scan(&store, &payload, &ns_table, chunk).await,
                        write(&store, &payload, chunk).await,
                        record(&store, &payload, &ns_table).await,
                    ];
                    for (times, step) in times.iter_mut().zip(steps) {
                        times.push(step);
                    }
                    clear(&staging);
                }
                let size = payload.len() as f64 / 1e6;
                let cells: Vec<_> = times
                    .iter_mut()
                    .map(|times| {
                        times.sort();
                        let ms = times[ROUNDS / 2].as_secs_f64() * 1e3;
                        format!("{ms:6.1} ({:4.2})", ms / size)
                    })
                    .collect();
                println!(
                    "{records:<8} {tx:>9} {chunking:>6} {size:>5.0} | {}",
                    cells.join(" ")
                );
            }
        }
    }
}

/// The time `hold` takes for `payload` in chunks of `chunk` bytes.
async fn hold(store: &PayloadStore, payload: &Bytes, ns_table: &NsTable, chunk: usize) -> Duration {
    let commitment = fresh_commitment();
    let chunks = stream::iter(chunks(payload, chunk).map(Ok));
    let start = Instant::now();
    store
        .hold(&commitment, ns_table, payload.len() as u64, chunks)
        .await
        .unwrap();
    start.elapsed()
}

/// The time the store's scan of `payload` takes, alone, for chunks of `chunk` bytes.
async fn scan(store: &PayloadStore, payload: &Bytes, ns_table: &NsTable, chunk: usize) -> Duration {
    let start = Instant::now();
    let scan = Scan::new(ns_table, payload.len() as u64).unwrap();
    let mut scanner = Scanner::new(scan, store.scans.clone());
    for chunk in chunks(payload, chunk) {
        scanner.update(chunk).await.unwrap();
    }
    scanner.finish().await.unwrap();
    start.elapsed()
}

/// The time staging `payload` takes, alone, written in chunks of `chunk` bytes, sync included.
async fn write(store: &PayloadStore, payload: &Bytes, chunk: usize) -> Duration {
    let staging = store.staging.as_ref().expect("the store stages");
    let start = Instant::now();
    let mut writer = staging.writer(&fresh_commitment()).await.unwrap();
    for chunk in chunks(payload, chunk) {
        writer.write(chunk).await.unwrap();
    }
    writer.finish().await.unwrap();
    start.elapsed()
}

/// The time the record writes of a held payload take, alone: its touch before the write, the read
/// of its record, its record once durable, and the look for waiting heights.
async fn record(store: &PayloadStore, payload: &Bytes, ns_table: &NsTable) -> Duration {
    let mut scan = Scan::new(ns_table, payload.len() as u64).unwrap();
    scan.update(payload).unwrap();
    let (info, index) = scan.finish().unwrap();
    let commitment = fresh_commitment();
    let records = &store.records;
    let start = Instant::now();
    records
        .touch(&commitment, &PayloadRecord::default())
        .await
        .unwrap();
    records.record(&commitment).await.unwrap();
    let durable = PayloadRecord {
        info: Some(info),
        index: Some(index),
        stored: false,
    };
    records.touch(&commitment, &durable).await.unwrap();
    records.waiting(&commitment).await.unwrap();
    start.elapsed()
}

/// `payload` in chunks of `chunk` bytes.
fn chunks(payload: &Bytes, chunk: usize) -> impl Iterator<Item = Bytes> + '_ {
    let chunk = chunk.min(payload.len()).max(1);
    (0..payload.len())
        .step_by(chunk)
        .map(move |start| payload.slice(start..(start + chunk).min(payload.len())))
}

/// A payload of about `mb` MB of transactions of `tx` bytes in four namespaces, and its namespace
/// table.
fn payload(mb: usize, tx: usize) -> (Bytes, NsTable) {
    let transactions: Vec<_> = (0..(mb * 1_000_000).div_ceil(tx))
        .map(|n| Transaction::new(NamespaceId::from(n as u32 % 4), vec![n as u8; tx]))
        .collect();
    let config = ChainConfig {
        max_block_size: (2 * mb as u64 * 1_000_000).into(),
        ..Default::default()
    };
    let (payload, ns_table) = Payload::from_transactions_sync(&transactions, config).unwrap();
    (Bytes::copy_from_slice(payload.raw_payload()), ns_table)
}

/// A payload store whose objects are files under `dir`.
fn objects(dir: &Path) -> Objects {
    let objects = dir.join("objects");
    std::fs::create_dir_all(&objects).unwrap();
    Objects::from_url(&Url::from_directory_path(objects).unwrap(), None).unwrap()
}

/// A commitment no case used before.
fn fresh_commitment() -> VidCommitment {
    static NEXT: AtomicU64 = AtomicU64::new(1_000);
    crate::chain::conformance::payload_commitment(NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Removes the staged payloads in `dir`.
fn clear(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let _ = std::fs::remove_file(entry.unwrap().path());
    }
}
