//! A benchmark of the path a payload takes from a decide log to the acknowledgement, over gRPC on
//! loopback, taken apart by what the store does with it.
//!
//! Run it with
//! `cargo test --release -p store-service --all-features --lib -- --ignored --nocapture grpc_path`.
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
use consensus_api::{
    DecideLogClient, DecideLogServer, MAX_PAYLOAD_OFFER_SIZE, PAYLOAD_CHUNK_SIZE,
    proto::{
        AckPayloadRequest, AckRequest, AckResponse, PayloadChunk, PayloadHead, PayloadOffer,
        SubscribeRequest, SubscribeResponse, TakePayloadsRequest, decide_log_server::DecideLog,
        payload_offer::Event,
    },
};
use consensus_store::mem::MemStore;
use espresso_types::{NamespaceId, NsTable, Payload, Transaction, v0_3::ChainConfig};
use futures::{StreamExt, stream::BoxStream};
use hotshot_types::{data::VidCommitment, traits::EncodeBytes};
use membership::MembershipStore;
use object_store::memory::InMemory;
use store_api::wire;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};
use tonic::{
    Request, Response, Status,
    transport::{Endpoint, Server, server::TcpIncoming},
};

use crate::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    payload::{Objects, PayloadStore, Scan, Scanner},
    state::StateStore,
    tmp_postgres::TmpPostgres,
};

/// The payload sizes measured, in MB, of 1 MB transactions.
const SIZES_MB: &[usize] = &[5, 20, 50, 100];

/// How often each case is measured; the median counts.
const ROUNDS: usize = 9;

/// The scan threads of the store, as on a c8gn.xlarge store host.
const SCAN_THREADS: usize = 4;

/// The offers a decide log has queued for a subscriber, as many as a consensus node queues.
const QUEUED_OFFERS: usize = 64;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark; run it on purpose"]
async fn grpc_path() {
    let postgres = TmpPostgres::init().await;
    let staging = tempfile::tempdir().unwrap();
    let store = staged_store(&postgres, staging.path()).await;
    println!("medians of {ROUNDS} in ms, ms/MB in brackets; offer to acknowledgement");
    println!(
        "{:>5} | {:>13} {:>13} {:>13} {:>13} {:>13}",
        "MB", "grpc", "grpc tuned", "grpc+scan", "grpc+hold", "hold"
    );
    let drain = Log::serve().await;
    let tuned = Log::serve().await;
    let scan = Log::serve().await;
    let hold = Log::serve().await;
    tokio::spawn(take(drain.addr, Take::Drain, false));
    tokio::spawn(take(tuned.addr, Take::Drain, true));
    tokio::spawn(take(scan.addr, Take::Scan, true));
    let taking = store.clone();
    tokio::spawn(async move { super::payloads::run(hold.addr, &taking, None).await });
    for &mb in SIZES_MB {
        let (payload, ns_table) = payload(mb);
        let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for _ in 0..ROUNDS {
            let steps = [
                drain.offer(&payload, &ns_table).await,
                tuned.offer(&payload, &ns_table).await,
                scan.offer(&payload, &ns_table).await,
                hold.offer(&payload, &ns_table).await,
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
    }
}

/// What a taker does with a payload before it acknowledges it.
#[derive(Clone, Copy)]
enum Take {
    /// Drops its chunks.
    Drain,

    /// Scans its chunks with the store's scanner and scan threads, and drops them.
    Scan,
}

/// Takes payloads from the decide log at `addr` and acknowledges each after `take`, over a
/// connection with the HTTP/2 window and frames of the payload stream if `tuned`, else tonic's.
async fn take(addr: SocketAddr, take: Take, tuned: bool) {
    let scans = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(SCAN_THREADS)
            .build()
            .unwrap(),
    );
    let mut endpoint = Endpoint::from_shared(format!("http://{addr}")).unwrap();
    if tuned {
        endpoint = endpoint
            .initial_stream_window_size(super::payloads::WINDOW)
            .initial_connection_window_size(super::payloads::WINDOW)
            .max_frame_size(super::payloads::MAX_FRAME);
    }
    let channel = endpoint.connect().await.unwrap();
    let mut client =
        DecideLogClient::new(channel).max_decoding_message_size(MAX_PAYLOAD_OFFER_SIZE);
    let mut offers = client
        .take_payloads(TakePayloadsRequest {})
        .await
        .unwrap()
        .into_inner();
    while let Some(offer) = offers.next().await {
        let Some(Event::Head(head)) = offer.unwrap().event else {
            panic!("a chunk without a head");
        };
        let ns_table = NsTable::from_bytes_unchecked(&head.ns_table);
        let mut scanner = match take {
            Take::Drain => None,
            Take::Scan => {
                let scan = Scan::new(&ns_table, head.size).unwrap();
                Some(Scanner::new(scan, Some(scans.clone())))
            },
        };
        let mut left = head.size;
        while left > 0 {
            let Some(Event::Chunk(chunk)) = offers.next().await.unwrap().unwrap().event else {
                panic!("a payload ended early");
            };
            left -= chunk.data.len() as u64;
            if let Some(scanner) = &mut scanner {
                scanner.update(chunk.data).await.unwrap();
            }
        }
        if let Some(scanner) = scanner {
            scanner.finish().await.unwrap();
        }
        let ack = AckPayloadRequest {
            view: head.view,
            payload_commitment: head.payload_commitment,
        };
        client.ack_payload(ack).await.unwrap();
    }
}

/// The time the store takes to hold `payload`, given in chunks as the decide log sends them,
/// without gRPC.
async fn hold_in_process(store: &LocalStore, payload: &Bytes, ns_table: &NsTable) -> Duration {
    let chunks = futures::stream::iter(chunks(payload).map(Ok));
    let start = Instant::now();
    store
        .hold_payload(&fresh_commitment(), ns_table, payload.len() as u64, chunks)
        .await
        .unwrap();
    start.elapsed()
}

/// A decide log that offers what it is given to its one payload subscription, and reports each
/// acknowledgement.
#[derive(Default)]
struct Log {
    offers: Mutex<Option<mpsc::Receiver<Result<PayloadOffer, Status>>>>,
    acks: Mutex<Option<oneshot::Sender<()>>>,
}

/// A served [`Log`], with what offers to it.
struct Served {
    addr: SocketAddr,
    log: Arc<Log>,
    offers: mpsc::Sender<Result<PayloadOffer, Status>>,
}

impl Log {
    async fn serve() -> Served {
        let (offers, offers_rx) = mpsc::channel(QUEUED_OFFERS);
        let log = Arc::new(Log {
            offers: Mutex::new(Some(offers_rx)),
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(DecideLogServer::from_arc(log.clone()))
                .serve_with_incoming(TcpIncoming::from(listener)),
        );
        Served { addr, log, offers }
    }
}

impl Served {
    /// The time from offering `payload`, as a consensus node sends it, to its acknowledgement.
    async fn offer(&self, payload: &Bytes, ns_table: &NsTable) -> Duration {
        let (acked, ack) = oneshot::channel();
        *self.log.acks.lock().unwrap() = Some(acked);
        let start = Instant::now();
        let head = PayloadHead {
            view: 1,
            payload_commitment: wire::encode(&fresh_commitment()).unwrap(),
            ns_table: Bytes::copy_from_slice(&ns_table.encode()),
            size: payload.len() as u64,
        };
        let send = |event| PayloadOffer { event: Some(event) };
        self.offers.send(Ok(send(Event::Head(head)))).await.unwrap();
        for data in chunks(payload) {
            let chunk = Event::Chunk(PayloadChunk { data });
            self.offers.send(Ok(send(chunk))).await.unwrap();
        }
        ack.await.unwrap();
        start.elapsed()
    }
}

#[tonic::async_trait]
impl DecideLog for Log {
    type SubscribeStream = BoxStream<'static, Result<SubscribeResponse, Status>>;
    type TakePayloadsStream = BoxStream<'static, Result<PayloadOffer, Status>>;

    async fn subscribe(
        &self,
        _: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        Ok(Response::new(futures::stream::pending().boxed()))
    }

    async fn ack(&self, _: Request<AckRequest>) -> Result<Response<AckResponse>, Status> {
        Ok(Response::new(AckResponse {}))
    }

    async fn take_payloads(
        &self,
        _: Request<TakePayloadsRequest>,
    ) -> Result<Response<Self::TakePayloadsStream>, Status> {
        let offers = self.offers.lock().unwrap().take();
        let offers = offers.expect("one payload subscription");
        let offers = futures::stream::unfold(offers, |mut offers| async move {
            offers.recv().await.map(|offer| (offer, offers))
        });
        Ok(Response::new(offers.boxed()))
    }

    async fn ack_payload(
        &self,
        _: Request<AckPayloadRequest>,
    ) -> Result<Response<AckResponse>, Status> {
        let acked = self.acks.lock().unwrap().take();
        if let Some(acked) = acked {
            let _ = acked.send(());
        }
        Ok(Response::new(AckResponse {}))
    }
}

/// Removes the payloads staged in `dir`, so that the tmpfs holds no more than a round's.
fn clear(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let _ = std::fs::remove_file(entry.unwrap().path());
    }
}

/// A store that stages payloads under `staging` and records them in Postgres, as a store service.
async fn staged_store(postgres: &TmpPostgres, staging: &std::path::Path) -> LocalStore {
    let pool = postgres.pool().await;
    let chain = ChainStore::postgres(pool.clone()).await.unwrap();
    let objects = Objects::new(Arc::new(InMemory::new()), "payloads", None).unwrap();
    let payloads = PayloadStore::postgres(pool, chain, objects)
        .await
        .unwrap()
        .with_scan_threads(SCAN_THREADS)
        .unwrap();
    // The uploader does not run: each round removes what it staged.
    let (payloads, _uploader) = payloads.staged(staging.to_path_buf()).await.unwrap();
    LocalStore::new(
        payloads,
        EpochStore::memory(),
        MembershipStore::kv(Arc::new(MemStore::new())),
        StateStore::memory(),
    )
}

/// `payload` in the chunks a consensus node sends.
fn chunks(payload: &Bytes) -> impl Iterator<Item = Bytes> + '_ {
    (0..payload.len())
        .step_by(PAYLOAD_CHUNK_SIZE)
        .map(move |start| payload.slice(start..(start + PAYLOAD_CHUNK_SIZE).min(payload.len())))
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
