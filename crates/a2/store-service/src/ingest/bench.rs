//! A benchmark of the path a payload takes from a consensus node's payload stream to the
//! acknowledgement, on loopback, taken apart by what the store does with it.
//!
//! Run it with
//! `cargo test --release -p store-service --all-features --lib -- --ignored --nocapture payload_path`.
//! Staging and Postgres go to the system's temporary directory, which should be a tmpfs, so that
//! no disk takes part.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use consensus_api::payloads::{
    CHUNK_SIZE, PayloadAck, PayloadHead, read_frame, read_payload, write_frame, write_payload,
};
use consensus_store::mem::MemStore;
use espresso_types::{NamespaceId, NsTable, Payload, Transaction, v0_3::ChainConfig};
use futures::TryStreamExt;
use hotshot_metrics::prometheus::PrometheusMetrics;
use hotshot_types::{data::VidCommitment, traits::EncodeBytes};
use membership::MembershipStore;
use object_store::memory::InMemory;
use store_api::wire;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    payload::{HoldMetrics, Objects, PayloadStore, Scan, Scanner},
    state::StateStore,
    tmp_postgres::TmpPostgres,
};

/// The payload sizes measured, in MB, of 1 MB transactions.
const SIZES_MB: &[usize] = &[5, 20, 50, 100];

/// How often each case is measured; the median counts.
const ROUNDS: usize = 9;

/// The scan threads of the store, as on a c8gn.xlarge store host.
const SCAN_THREADS: usize = 4;

/// The steps of a hold, as [`HoldMetrics`] names them.
const HOLD_STEPS: &[&str] = &["open", "stream", "scan", "finish", "record", "fill"];

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark; run it on purpose"]
async fn payload_path() {
    let postgres = TmpPostgres::init().await;
    let staging = tempfile::tempdir().unwrap();
    let metrics = PrometheusMetrics::default();
    let store = staged_store(&postgres, staging.path(), &metrics).await;
    println!("medians of {ROUNDS} in ms, ms/MB in brackets; offer to acknowledgement");
    println!(
        "{:>5} | {:>13} {:>13} {:>13} {:>13}",
        "MB", "stream", "stream+scan", "stream+hold", "hold"
    );
    let drain = Node::serve().await;
    let scan = Node::serve().await;
    let hold = Node::serve().await;
    tokio::spawn(take(drain.addr, Take::Drain));
    tokio::spawn(take(scan.addr, Take::Scan));
    let taking = store.clone();
    let hold_addr = hold.addr;
    tokio::spawn(async move { super::payloads::run(hold_addr, &taking, None).await });
    let mut hold_steps = Vec::new();
    for &mb in SIZES_MB {
        let (payload, ns_table) = payload(mb);
        let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let mut step_sums = vec![0.0; HOLD_STEPS.len()];
        for _ in 0..ROUNDS {
            let before = hold_sums(&metrics);
            let streamed = hold.offer(&payload, &ns_table).await;
            for (sum, (after, before)) in step_sums.iter_mut().zip(hold_sums(&metrics).zip(before))
            {
                *sum += after - before;
            }
            let steps = [
                drain.offer(&payload, &ns_table).await,
                scan.offer(&payload, &ns_table).await,
                streamed,
                hold_in_process(&store, &payload, &ns_table).await,
            ];
            for (times, step) in times.iter_mut().zip(steps) {
                times.push(step);
            }
            clear(staging.path());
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
        println!("{size:>5.0} | {}", cells.join(" "));
        hold_steps.push((size, step_sums));
    }
    println!("\nstream+hold by step, means in ms");
    let header: Vec<_> = HOLD_STEPS.iter().map(|step| format!("{step:>7}")).collect();
    println!("{:>5} | {}", "MB", header.join(" "));
    for (size, sums) in hold_steps {
        let cells: Vec<_> = sums
            .iter()
            .map(|sum| format!("{:7.1}", sum / ROUNDS as f64 * 1e3))
            .collect();
        println!("{size:>5.0} | {}", cells.join(" "));
    }
}

/// The seconds each step of [`HOLD_STEPS`] has taken in all holds so far.
fn hold_sums(metrics: &PrometheusMetrics) -> std::vec::IntoIter<f64> {
    let exported = metrics.export().unwrap();
    let sums: Vec<_> = HOLD_STEPS
        .iter()
        .map(|step| {
            let name = format!("payload_hold_{step}_seconds_sum ");
            exported
                .lines()
                .find_map(|line| line.strip_prefix(&name))
                .map_or(0.0, |sum| sum.trim().parse().unwrap())
        })
        .collect();
    sums.into_iter()
}

/// What a taker does with a payload before it acknowledges it.
#[derive(Clone, Copy)]
enum Take {
    /// Drops its chunks.
    Drain,

    /// Scans its chunks with the store's scanner and scan threads, and drops them.
    Scan,
}

/// Takes payloads from the payload stream at `addr` and acknowledges each after `take`.
async fn take(addr: SocketAddr, take: Take) {
    let scans = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(SCAN_THREADS)
            .build()
            .unwrap(),
    );
    let socket = TcpStream::connect(addr).await.unwrap();
    socket.set_nodelay(true).unwrap();
    let (mut reader, mut writer) = socket.into_split();
    while let Some(head) = read_frame::<PayloadHead>(&mut reader).await.unwrap() {
        let ns_table = NsTable::from_bytes_unchecked(&head.ns_table);
        let mut scanner = match take {
            Take::Drain => None,
            Take::Scan => {
                let scan = Scan::new(&ns_table, head.size).unwrap();
                Some(Scanner::new(scan, Some(scans.clone())))
            },
        };
        let mut chunks = std::pin::pin!(read_payload(&mut reader, head.size));
        while let Some(chunk) = chunks.try_next().await.unwrap() {
            if let Some(scanner) = &mut scanner {
                scanner.update(chunk).await.unwrap();
            }
        }
        if let Some(scanner) = scanner {
            scanner.finish().await.unwrap();
        }
        let ack = PayloadAck {
            view: head.view,
            payload_commitment: head.payload_commitment,
        };
        write_frame(&mut writer, &ack).await.unwrap();
    }
}

/// The time the store takes to hold `payload`, given in the chunks the store reads, without the
/// payload stream.
async fn hold_in_process(store: &LocalStore, payload: &Bytes, ns_table: &NsTable) -> Duration {
    let chunks = futures::stream::iter(chunks(payload).map(Ok));
    let start = Instant::now();
    store
        .hold_payload(&fresh_commitment(), ns_table, payload.len() as u64, chunks)
        .await
        .unwrap();
    start.elapsed()
}

/// A consensus node's payload stream, which sends what it is offered to its one connection and
/// reports each acknowledgement.
struct Node {
    addr: SocketAddr,
    offers: mpsc::Sender<(PayloadHead, Bytes)>,
    acks: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl Node {
    async fn serve() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (offers, mut offers_rx) = mpsc::channel::<(PayloadHead, Bytes)>(1);
        let acks: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::default();
        let acked = acks.clone();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let (mut reader, mut writer) = socket.into_split();
            let send = async {
                while let Some((head, payload)) = offers_rx.recv().await {
                    write_payload(&mut writer, &head, &payload).await.unwrap();
                }
            };
            let take_acks = async {
                while read_frame::<PayloadAck>(&mut reader)
                    .await
                    .unwrap()
                    .is_some()
                {
                    let acked = acked.lock().unwrap().take();
                    if let Some(acked) = acked {
                        let _ = acked.send(());
                    }
                }
            };
            tokio::join!(send, take_acks);
        });
        Self { addr, offers, acks }
    }

    /// The time from offering `payload` to its acknowledgement.
    ///
    /// A store that failed to hold a payload reconnects, which this node does not accept, so the
    /// acknowledgement does not come.
    async fn offer(&self, payload: &Bytes, ns_table: &NsTable) -> Duration {
        let (acked, ack) = oneshot::channel();
        *self.acks.lock().unwrap() = Some(acked);
        let start = Instant::now();
        let head = PayloadHead {
            view: 1,
            payload_commitment: wire::encode(&fresh_commitment()).unwrap(),
            ns_table: Bytes::copy_from_slice(&ns_table.encode()),
            size: payload.len() as u64,
        };
        self.offers.send((head, payload.clone())).await.unwrap();
        timeout(Duration::from_secs(60), ack)
            .await
            .expect("the payload is acknowledged")
            .unwrap();
        start.elapsed()
    }
}

/// Removes the payloads staged in `dir`, so that the tmpfs holds no more than a round's.
fn clear(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let _ = std::fs::remove_file(entry.unwrap().path());
    }
}

/// A store that stages payloads under `staging` and records them in Postgres, as a store service.
async fn staged_store(
    postgres: &TmpPostgres,
    staging: &std::path::Path,
    metrics: &PrometheusMetrics,
) -> LocalStore {
    let pool = postgres.pool().await;
    let chain = ChainStore::postgres(pool.clone()).await.unwrap();
    let objects = Objects::new(Arc::new(InMemory::new()), "payloads", None).unwrap();
    let payloads = PayloadStore::postgres(pool, chain, objects)
        .await
        .unwrap()
        .with_scan_threads(SCAN_THREADS)
        .unwrap()
        .with_hold_metrics(HoldMetrics::new(metrics));
    // The uploader does not run: each round removes what it staged.
    let (payloads, _uploader) = payloads.staged(staging.to_path_buf()).await.unwrap();
    LocalStore::new(
        payloads,
        EpochStore::memory(),
        MembershipStore::kv(Arc::new(MemStore::new())),
        StateStore::memory(),
    )
}

/// `payload` in the chunks the store reads from the payload stream.
fn chunks(payload: &Bytes) -> impl Iterator<Item = Bytes> + '_ {
    (0..payload.len())
        .step_by(CHUNK_SIZE)
        .map(move |start| payload.slice(start..(start + CHUNK_SIZE).min(payload.len())))
}

/// A payload of about `mb` MB of 1 MB transactions in four namespaces, and its namespace table.
fn payload(mb: usize) -> (Bytes, NsTable) {
    let transactions: Vec<_> = (0..mb)
        .map(|n| Transaction::new(NamespaceId::from(n as u32 % 4), vec![n as u8; 1_000_000]))
        .collect();
    let config = ChainConfig {
        max_block_size: (2 * mb as u64 * 1_000_000).into(),
        ..Default::default()
    };
    let (payload, ns_table) = Payload::from_transactions_sync(&transactions, config).unwrap();
    (Bytes::copy_from_slice(payload.raw_payload()), ns_table)
}

/// A commitment no case used before.
fn fresh_commitment() -> VidCommitment {
    static NEXT: AtomicU64 = AtomicU64::new(1_000);
    crate::chain::conformance::payload_commitment(NEXT.fetch_add(1, Ordering::Relaxed))
}
