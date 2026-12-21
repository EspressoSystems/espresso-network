//! The payload store over each kind of [`Records`], checked against every kind.

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use espresso_types::{
    Leaf2, NamespaceId, NodeState, NsTable, Payload, Transaction, ValidatedState,
};
use futures::TryStreamExt;
use hotshot_metrics::{NoMetrics, prometheus::PrometheusMetrics};
use hotshot_types::{
    data::{BlockNumber, VidCommitment},
    simple_certificate::QuorumCertificate2,
    traits::BlockPayload,
};
use object_store::memory::InMemory;
use store_api::{
    IndexRefusal, Item, Missing, Order, Part, Parts, PayloadSource, PayloadStatus, Totals,
};
use tokio::time::{sleep, timeout};
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use super::{
    HoldMetrics, Objects, PayloadStore, Scan, UploadMetrics,
    records::{PayloadRecord, Records},
};
use crate::chain::{ChainStore, conformance::h};

/// Runs every check on new empty records from `fresh()`.
///
/// Every kind of records must pass them.
pub(crate) async fn conformance<F, Fut, R>(mut fresh: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = R>,
    R: Records,
{
    stores_and_reads_payloads(store(fresh().await)).await;
    a_block_gets_its_payload_whichever_comes_first(store(fresh().await)).await;
    saving_again_fills_what_a_stopped_write_left(store(fresh().await)).await;
    a_payload_that_cannot_be_indexed_is_marked(store(fresh().await)).await;
    uploads_staged_payloads_also_after_a_restart(store(fresh().await)).await;
    uploads_staged_payloads_at_once_and_times_them(store(fresh().await)).await;
    times_each_step_of_holding_a_new_payload(store(fresh().await)).await;
    serves_recent_payloads_from_memory(store(fresh().await)).await;
    scans_and_stages_large_payloads_as_they_come(store(fresh().await)).await;
    stops_writing_a_payload_longer_than_its_size(store(fresh().await)).await;
    prunes_only_payloads_no_block_has(store(fresh().await)).await;
}

/// A payload store over `records`, a chain in memory and an object store in memory.
fn store(records: impl Records) -> PayloadStore {
    PayloadStore {
        chain: ChainStore::memory(),
        objects: Objects::new(Arc::new(InMemory::new()), "payloads", None).unwrap(),
        records: Arc::new(records),
        staging: None,
        recent: None,
        scans: None,
        hold_metrics: None,
    }
}

async fn stores_and_reads_payloads(store: PayloadStore) {
    let (commitment, ns_table) = (commitment(1), empty_ns_table());
    assert_eq!(
        store.status(&commitment).await.unwrap(),
        PayloadStatus::default()
    );
    assert!(store.read(&commitment, None).await.unwrap().is_none());

    let payload = Bytes::from(vec![7; 2 * store_api::wire::CHUNK_SIZE + 5]);
    store
        .upload(&commitment, &ns_table, payload.clone())
        .await
        .unwrap();
    let stored = PayloadStatus {
        held: true,
        stored: true,
    };
    assert_eq!(store.status(&commitment).await.unwrap(), stored);
    assert_eq!(read(&store, &commitment, None).await, payload);
    assert_eq!(
        read(&store, &commitment, Some(3..9)).await,
        payload.slice(3..9)
    );
    // A range is cut to the payload.
    let end = payload.len() as u64;
    assert_eq!(
        read(&store, &commitment, Some(end - 2..end + 9)).await,
        payload.slice(end as usize - 2..)
    );
    assert_eq!(
        read(&store, &commitment, Some(end + 1..end + 9)).await,
        Bytes::new()
    );
}

async fn a_block_gets_its_payload_whichever_comes_first(store: PayloadStore) {
    let (payload, ns_table) = payload_with_transactions();
    let first = item(0, commitment(2)).await;
    let second = item(1, commitment(2)).await;
    let commitment = commitment(2);

    // The first block comes before the payload, the second after it.
    save(&store, &first).await;
    assert_eq!(missing(&store, Part::PayloadInfo).await, vec![h(0)..h(1)]);
    hold(&store, &commitment, &ns_table, payload.clone()).await;
    save(&store, &second).await;

    let chain = &store.chain;
    for part in [Part::PayloadInfo, Part::Index, Part::PayloadStored] {
        assert_eq!(missing(&store, part).await, vec![], "{part:?}");
    }
    let record = chain.record(h(1)).await.unwrap().unwrap();
    let info = record.parts().unwrap().payload_info.unwrap();
    assert_eq!(info.size, payload.len() as u64);
    assert_eq!(info.num_transactions, 2);
    let totals = chain.totals(h(0)..=h(1), None).await.unwrap();
    let both = Totals {
        transactions: 4,
        bytes: 2 * payload.len() as u64,
    };
    assert_eq!(totals.totals, both);
    assert_eq!(totals.refused, 0);
    let (hash, _) = transactions();
    let found = chain.find_transaction(&hash).await.unwrap().unwrap();
    assert_eq!((found.height, found.position), (h(0), 0));
    // Both are filled, so neither waits any more.
    assert!(store.records.waiting(&commitment).await.unwrap().is_empty());
}

/// A write that recorded the payload and stopped before it filled the waiting heights is
/// completed by the next write of the payload, which finds it recorded.
async fn saving_again_fills_what_a_stopped_write_left(store: PayloadStore) {
    let (payload, ns_table) = payload_with_transactions();
    let commitment = commitment(6);
    save(&store, &item(0, commitment).await).await;
    let mut scan = Scan::new(&ns_table, payload.len() as u64).unwrap();
    scan.update(&payload).unwrap();
    let (info, index) = scan.finish().unwrap();
    let recorded = PayloadRecord {
        info: Some(info),
        index: Some(index),
        stored: false,
    };
    store.records.touch(&commitment, &recorded).await.unwrap();
    assert_eq!(missing(&store, Part::Index).await, vec![h(0)..h(1)]);

    hold(&store, &commitment, &ns_table, payload.clone()).await;
    assert_eq!(missing(&store, Part::PayloadInfo).await, vec![]);
    assert_eq!(missing(&store, Part::Index).await, vec![]);

    store
        .objects
        .put(&commitment, payload.clone())
        .await
        .unwrap();
    let stored = PayloadRecord {
        stored: true,
        ..Default::default()
    };
    store.records.touch(&commitment, &stored).await.unwrap();
    assert_eq!(missing(&store, Part::PayloadStored).await, vec![h(0)..h(1)]);
    store.upload(&commitment, &ns_table, payload).await.unwrap();
    assert_eq!(missing(&store, Part::PayloadStored).await, vec![]);
    assert!(store.records.waiting(&commitment).await.unwrap().is_empty());
}

/// A payload the store refuses to index gets an index that says so, which completes its height and
/// which the totals count apart; one whose chunks fall short of its size is not kept.
async fn a_payload_that_cannot_be_indexed_is_marked(store: PayloadStore) {
    let (payload, ns_table) = payload_with_transactions();
    let (refused, short) = (commitment(7), commitment(8));
    save(&store, &item(0, refused).await).await;
    // The empty namespace table does not fit a payload with bytes.
    let empty = empty_ns_table();
    store
        .upload(&refused, &empty, payload.clone())
        .await
        .unwrap();
    assert_eq!(missing(&store, Part::Index).await, vec![]);
    let record = store.records.record(&refused).await.unwrap().unwrap();
    let index = record.index.unwrap();
    assert_eq!(index.refused, Some(IndexRefusal::NamespaceTable));
    assert!(index.transactions.is_empty());
    let totals = store.chain.totals(h(0)..=h(0), None).await.unwrap();
    assert_eq!(totals.totals, Totals::default());
    assert_eq!(totals.refused, 1);
    let of_namespace = store
        .chain
        .totals(h(0)..=h(0), Some(NamespaceId::from(1u32)));
    assert_eq!(of_namespace.await.unwrap().refused, 1);

    let size = payload.len() as u64 + 1;
    let chunks = futures::stream::once(async { Ok(payload) });
    let held = store.hold(&short, &ns_table, size, chunks).await;
    assert!(held.is_err());
    assert_eq!(
        store.status(&short).await.unwrap(),
        PayloadStatus::default()
    );
    assert!(store.read(&short, None).await.unwrap().is_none());
}

async fn uploads_staged_payloads_also_after_a_restart(store: PayloadStore) {
    let dir = tempfile::tempdir().unwrap();
    let (commitment, ns_table) = (commitment(3), empty_ns_table());
    let payload = Bytes::from_static(b"staged");
    save(&store, &item(0, commitment).await).await;

    // The first run stages the payload and stops before uploading it.
    let (staged, uploader) = store.clone().staged(dir.path().into()).await.unwrap();
    hold(&staged, &commitment, &ns_table, payload.clone()).await;
    drop(uploader);
    let staged_bytes = staged.staged_bytes().expect("the store stages");
    assert_eq!(staged_bytes.now(), payload.len() as u64);
    let held = PayloadStatus {
        held: true,
        stored: false,
    };
    assert_eq!(store.status(&commitment).await.unwrap(), held);
    assert!(store.read(&commitment, None).await.unwrap().is_none());
    assert_eq!(missing(&store, Part::PayloadInfo).await, vec![]);
    assert_eq!(missing(&store, Part::PayloadStored).await, vec![h(0)..h(1)]);
    // A partial write, never reported durable.
    std::fs::write(dir.path().join(".partial"), b"x").unwrap();

    // The next run counts what is staged, but not the partial write, and uploads it.
    let (staged, uploader) = store.clone().staged(dir.path().into()).await.unwrap();
    let mut staged_bytes = staged.staged_bytes().expect("the store stages");
    assert_eq!(staged_bytes.now(), payload.len() as u64);
    tokio::spawn(uploader.run(UploadMetrics::new(&NoMetrics)));
    timeout(Duration::from_secs(10), async {
        while !store.status(&commitment).await.unwrap().stored {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the payload is uploaded");
    assert_eq!(read(&store, &commitment, None).await, payload);
    assert_eq!(missing(&store, Part::PayloadStored).await, vec![]);
    timeout(Duration::from_secs(10), async {
        while std::fs::read_dir(dir.path()).unwrap().next().is_some() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("nothing is left staged");
    timeout(Duration::from_secs(10), staged_bytes.below(1))
        .await
        .expect("the upload takes the payload off the bytes staged");

    // What else the directory holds does not count as staged.
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("lost+found")).unwrap();
    std::fs::write(dir.path().join("notes"), b"not a payload").unwrap();
    let (staged, _uploader) = store.clone().staged(dir.path().into()).await.unwrap();
    assert_eq!(staged.staged_bytes().expect("the store stages").now(), 0);
}

async fn uploads_staged_payloads_at_once_and_times_them(store: PayloadStore) {
    let dir = tempfile::tempdir().unwrap();
    let ns_table = empty_ns_table();
    let (staged, uploader) = store.clone().staged(dir.path().into()).await.unwrap();
    let metrics = PrometheusMetrics::default();
    tokio::spawn(uploader.run(UploadMetrics::new(&metrics)));
    let count = 10;
    let payloads: Vec<_> = (0..count)
        .map(|n| (commitment(100 + n), Bytes::from(vec![n as u8; 10])))
        .collect();
    for (n, (commitment, payload)) in payloads.iter().enumerate() {
        save(&store, &item(n as u64, *commitment).await).await;
        hold(&staged, commitment, &ns_table, payload.clone()).await;
    }
    for (commitment, payload) in &payloads {
        timeout(Duration::from_secs(10), async {
            while !store.status(commitment).await.unwrap().stored {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the payload is uploaded");
        assert_eq!(read(&store, commitment, None).await, *payload);
    }
    // Each upload is timed once it has recorded its payload as stored.
    let timed = |exported: &str| {
        ["payload_staged_seconds", "payload_upload_seconds"]
            .iter()
            .all(|histogram| exported.contains(&format!("{histogram}_count {count}")))
    };
    timeout(Duration::from_secs(10), async {
        while !timed(&metrics.export().unwrap()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every upload is timed");
}

async fn times_each_step_of_holding_a_new_payload(store: PayloadStore) {
    let dir = tempfile::tempdir().unwrap();
    let ns_table = empty_ns_table();
    let metrics = PrometheusMetrics::default();
    let (staged, _uploader) = store.clone().staged(dir.path().into()).await.unwrap();
    let staged = staged.with_hold_metrics(HoldMetrics::new(&metrics));
    let (commitment, payload) = (commitment(7), Bytes::from_static(b"timed payload"));
    save(&store, &item(0, commitment).await).await;
    hold(&staged, &commitment, &ns_table, payload.clone()).await;
    // Holding it again finds it held, which is not timed.
    hold(&staged, &commitment, &ns_table, payload).await;
    let exported = metrics.export().unwrap();
    for step in [
        "open", "stream", "scan", "finish", "record", "fill", "total",
    ] {
        let count = format!("payload_hold_{step}_seconds_count 1");
        assert!(exported.contains(&count), "{count} in {exported}");
    }
}

async fn prunes_only_payloads_no_block_has(store: PayloadStore) {
    let ns_table = empty_ns_table();
    let (kept, unused) = (commitment(4), commitment(5));
    save(&store, &item(0, kept).await).await;
    for commitment in [kept, unused] {
        store
            .upload(&commitment, &ns_table, Bytes::from_static(b"payload"))
            .await
            .unwrap();
    }

    // Every payload was last in use before this time.
    let later = SystemTime::now() + Duration::from_secs(3600);
    assert_eq!(store.prune(later).await.unwrap(), 1);
    assert!(store.status(&kept).await.unwrap().stored);
    assert_eq!(
        store.status(&unused).await.unwrap(),
        PayloadStatus::default()
    );
    assert!(store.read(&unused, None).await.unwrap().is_none());
    // The payload of the block is in use again, so it is not looked at again soon.
    assert_eq!(store.prune(SystemTime::now()).await.unwrap(), 0);
}

/// A payload of many chunks, staged and scanned on threads of the store's own, is staged whole and
/// indexed as a scan that reads it at once indexes it.
async fn scans_and_stages_large_payloads_as_they_come(store: PayloadStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = store.with_scan_threads(2).unwrap();
    let (store, _uploader) = store.staged(dir.path().into()).await.unwrap();
    let (payload, ns_table) = large_payload_with_transactions();
    let commitment = commitment(13);
    let size = payload.len() as u64;
    let chunks: Vec<_> = (0..payload.len())
        .step_by(store_api::wire::CHUNK_SIZE)
        .map(|start| {
            let end = (start + store_api::wire::CHUNK_SIZE).min(payload.len());
            Ok(payload.slice(start..end))
        })
        .collect();
    assert!(chunks.len() > 2, "the payload comes in many chunks");
    let chunks = futures::stream::iter(chunks);
    store
        .hold(&commitment, &ns_table, size, chunks)
        .await
        .unwrap();

    let staged: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(staged, [payload.to_vec()]);
    let mut scan = Scan::new(&ns_table, size).unwrap();
    scan.payload.update(&payload).unwrap();
    scan.blake3.update(&payload);
    let (info, index) = scan.finish().unwrap();
    let record = store.records.record(&commitment).await.unwrap().unwrap();
    assert_eq!(record.info, Some(info));
    assert_eq!(record.index, Some(index.clone()));
    assert!(index.refused.is_none());
    assert_eq!(index.transactions.len(), 2000);
}

/// A payload that goes on past its size stops being written once its scan finds it too long,
/// rather than at its end, and is not kept.
async fn stops_writing_a_payload_longer_than_its_size(store: PayloadStore) {
    let dir = tempfile::tempdir().unwrap();
    let (store, _uploader) = store.staged(dir.path().into()).await.unwrap();
    let commitment = commitment(14);
    let chunk = Bytes::from(vec![7; 256 << 10]);
    let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = taken.clone();
    let chunks = futures::stream::iter((0..1000).map(move |_| {
        counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(chunk.clone())
    }));
    let size = 2 * (256 << 10);
    let held = store
        .hold(&commitment, &empty_ns_table(), size, chunks)
        .await;
    assert!(held.is_err());
    let taken = taken.load(std::sync::atomic::Ordering::Relaxed);
    assert!(taken < 100, "it took {taken} chunks");
    assert_eq!(
        store.status(&commitment).await.unwrap(),
        PayloadStatus::default()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// A payload of 2000 transactions of 8 KiB each, more than the bytes staged before their writeback
/// starts, and its namespace table.
fn large_payload_with_transactions() -> (Bytes, NsTable) {
    let transactions: Vec<_> = (0..2000u32)
        .map(|n| Transaction::new(NamespaceId::from(n % 4), vec![n as u8; 8 << 10]))
        .collect();
    let config = espresso_types::v0_3::ChainConfig {
        max_block_size: (64u64 << 20).into(),
        ..Default::default()
    };
    let (payload, ns_table) = Payload::from_transactions_sync(&transactions, config).unwrap();
    (Bytes::copy_from_slice(payload.raw_payload()), ns_table)
}

/// Holds `payload` as ingest does, in chunks of a few bytes.
async fn hold(
    store: &PayloadStore,
    commitment: &VidCommitment,
    ns_table: &NsTable,
    payload: Bytes,
) {
    let chunks: Vec<_> = (0..payload.len())
        .step_by(5)
        .map(|start| Ok(payload.slice(start..(start + 5).min(payload.len()))))
        .collect();
    let size = payload.len() as u64;
    let held = store.hold(commitment, ns_table, size, futures::stream::iter(chunks));
    held.await.unwrap();
}

/// A store that keeps recent payloads serves one from the buffers it was written from once it is
/// durable, before it is uploaded and rather than its URL, whole or in part. One larger than the
/// cache is served only once uploaded.
async fn serves_recent_payloads_from_memory(store: PayloadStore) {
    let dir = tempfile::tempdir().unwrap();
    let url = "http://objects.example/".parse().unwrap();
    let objects = Objects::new(Arc::new(InMemory::new()), "payloads", Some(url)).unwrap();
    let limit = 2 * store_api::wire::CHUNK_SIZE as u64;
    let store = PayloadStore { objects, ..store }.with_recent_payloads(limit);
    // Not run: the payloads stay staged.
    let (store, _uploader) = store.staged(dir.path().into()).await.unwrap();
    let ns_table = empty_ns_table();

    let (kept, large) = (commitment(5), commitment(6));
    let payload = Bytes::from(vec![7; store_api::wire::CHUNK_SIZE + 10]);
    let size = payload.len() as u64;
    let chunks = futures::stream::iter([Ok(payload.clone())]);
    store.hold(&kept, &ns_table, size, chunks).await.unwrap();
    assert!(!store.status(&kept).await.unwrap().stored);
    assert_eq!(read(&store, &kept, None).await, payload);
    let Some(PayloadSource::Chunks(part)) = store.read(&kept, Some(5..8)).await.unwrap() else {
        panic!("the kept payload is served from memory");
    };
    let part: Vec<Bytes> = part.try_collect().await.unwrap();
    assert_eq!(part, [payload.slice(5..8)]);
    assert_eq!(
        part[0].as_ptr(),
        payload[5..].as_ptr(),
        "the written buffer"
    );
    assert_eq!(read(&store, &kept, Some(3..3)).await, Bytes::new());

    let payload = Bytes::from(vec![8; limit as usize + 1]);
    let size = payload.len() as u64;
    let chunks = futures::stream::iter([Ok(payload)]);
    store.hold(&large, &ns_table, size, chunks).await.unwrap();
    assert!(store.read(&large, None).await.unwrap().is_none());
}

/// Saves `item` as [`LocalStore`](crate::LocalStore) does.
async fn save(store: &PayloadStore, item: &Item) {
    let commitment = item.proposal.payload_commitment();
    store.use_payload(&commitment).await.unwrap();
    store.chain.save(item, &Parts::default()).await.unwrap();
    store.describe(item.height(), &commitment).await.unwrap();
}

/// The bytes `store` serves of the payload `commitment` in `range`.
async fn read(
    store: &PayloadStore,
    commitment: &VidCommitment,
    range: Option<std::ops::Range<u64>>,
) -> Bytes {
    let Some(PayloadSource::Chunks(chunks)) = store.read(commitment, range).await.unwrap() else {
        panic!("the store serves no bytes of {commitment}");
    };
    let chunks: Vec<Bytes> = chunks.try_collect().await.unwrap();
    assert!(!chunks.is_empty(), "the bytes come in a chunk at least");
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk.len() <= store_api::wire::CHUNK_SIZE)
    );
    chunks.concat().into()
}

/// The heights of the chain without `part`.
async fn missing(store: &PayloadStore, part: Part) -> Vec<std::ops::Range<BlockNumber>> {
    let within = h(0)..h(100);
    let found = store
        .chain
        .missing(Missing::Part(part), within, 10, Order::OldestFirst);
    found.await.unwrap()
}

/// The block at `height` of the genesis chain, with the payload `commitment`.
pub(crate) async fn item(height: u64, commitment: VidCommitment) -> Item {
    let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
    let state = ValidatedState {
        chain_config: instance.chain_config.into(),
        ..Default::default()
    };
    let upgrade = Upgrade::trivial(NEW_PROTOCOL_VERSION);
    let mut proposal = Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await;
    *proposal.block_header_mut().height_mut() = height;
    *proposal.block_header_mut().payload_commitment_mut() = commitment;
    Item {
        proposal,
        cert1: QuorumCertificate2::genesis(&state, &instance, upgrade).await,
    }
}

/// The namespace table of a payload without namespaces.
fn empty_ns_table() -> NsTable {
    Payload::empty().1
}

/// A payload commitment, which differs for each `n`.
fn commitment(n: u64) -> VidCommitment {
    crate::chain::conformance::payload_commitment(n)
}

/// The two transactions of [`payload_with_transactions`], and the hash of the first.
fn transactions() -> (committable::Commitment<Transaction>, Vec<Transaction>) {
    let transactions = vec![
        Transaction::new(NamespaceId::from(1u32), vec![1, 2, 3]),
        Transaction::new(NamespaceId::from(2u32), vec![4]),
    ];
    (
        committable::Committable::commit(&transactions[0]),
        transactions,
    )
}

/// A payload with two transactions, and its namespace table.
fn payload_with_transactions() -> (Bytes, NsTable) {
    let (_, transactions) = transactions();
    let config = NodeState::mock().chain_config;
    let (payload, ns_table) = Payload::from_transactions_sync(&transactions, config).unwrap();
    (Bytes::copy_from_slice(payload.raw_payload()), ns_table)
}
