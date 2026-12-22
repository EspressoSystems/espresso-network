//! The contract of a [`Backend`], checked against every backend.

use std::{
    future::Future,
    ops::Range,
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use committable::Commitment;
use espresso_types::{NamespaceId, Transaction};
use hotshot_types::data::{BlockNumber, VidCommitment, vid_commitment};
use store_api::{
    Bounds, HeightTotals, IndexRefusal, Lookup, Missing,
    Order::{NewestFirst, OldestFirst},
    Part::{self, Cert2, CertsKnown, Index, StateCert, VidCommon},
    PayloadIndex, RangeTotals, Totals, TransactionLocation, TransactionPlace, TransactionRank,
};
use versions::NEW_PROTOCOL_VERSION;

use super::backend::{Backend, Limit, Read, Row};

/// A limit no check reaches.
const UNLIMITED: Limit = Limit {
    heights: u64::MAX,
    bytes: u64::MAX,
};

/// Runs every check on a new empty backend from `fresh()`.
///
/// Every backend must pass them.
pub(crate) async fn conformance<F, Fut, B>(mut fresh: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = B>,
    B: Backend,
{
    an_empty_backend_holds_nothing(&fresh().await).await;
    what_is_written_is_read_back(&fresh().await).await;
    parts_wait_for_their_item(&fresh().await).await;
    an_empty_part_is_present(&fresh().await).await;
    a_key_finds_its_height(&fresh().await).await;
    a_range_reads_its_items_in_height_order(&fresh().await).await;
    a_range_read_ends_at_its_limit(&fresh().await).await;
    a_certificate_finds_the_earliest_decided_height(&fresh().await).await;
    missing_heights_come_as_ranges(&fresh().await).await;
    writing_again_fills_only_what_is_missing(&fresh().await).await;
    pruning_deletes_and_refuses_what_is_before_the_floor(&fresh().await).await;
    gaps_start_at_the_floor(&fresh().await).await;
    gaps_fill_in_any_order(&fresh().await).await;
    the_index_is_an_empty_part(&fresh().await).await;
    the_index_finds_transactions_and_counts_them(&fresh().await).await;
    an_index_counts_once_its_item_comes(&fresh().await).await;
    a_refused_index_counts_apart(&fresh().await).await;
    a_write_with_a_bad_index_writes_nothing(&fresh().await).await;
    a_lease_has_one_holder_until_it_runs_out(&fresh().await).await;
    the_index_locates_transactions(&fresh().await).await;
    transactions_are_listed_by_rank(&fresh().await).await;
}

/// The row of `height`, with payload `payload`, from time `height`.
pub(crate) fn row(height: u64, payload: u64) -> Row {
    Row {
        block_hash: Commitment::from_raw(raw(height)),
        header: Commitment::from_raw(raw(height)),
        payload: payload_commitment(payload),
        time: height,
        item: Bytes::from(format!("item-{height}")),
    }
}

pub(crate) fn h(height: u64) -> BlockNumber {
    BlockNumber::new(height)
}

/// The time `seconds` after the epoch.
fn at(seconds: f64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs_f64(seconds)
}

/// 32 bytes that differ for each `n`.
fn raw(n: u64) -> [u8; 32] {
    let mut raw = [0; 32];
    raw[..8].copy_from_slice(&n.to_le_bytes());
    raw
}

/// The commitment to the `n`th payload, which differs for each `n`.
pub(crate) fn payload_commitment(n: u64) -> VidCommitment {
    vid_commitment(&n.to_le_bytes(), &[], 1, NEW_PROTOCOL_VERSION)
}

/// The hash of a transaction, which differs for each `n`.
pub(crate) fn tx(n: u8) -> Commitment<Transaction> {
    Commitment::from_raw([n; 32])
}

async fn an_empty_backend_holds_nothing(backend: &dyn Backend) {
    let bounds = backend.bounds().await.unwrap();
    assert_eq!(bounds, Bounds::default());
    let all = h(0)..h(u64::MAX);
    for what in [Missing::Item, Missing::Part(StateCert)] {
        let missing = backend.missing(what, all.clone(), 10, OldestFirst);
        assert!(missing.await.unwrap().is_empty());
    }
    assert_eq!(backend.read(h(0), &Part::ALL).await.unwrap(), None);
}

/// A write is read back, item and parts, and changes `changes`.
///
/// The parts come in [`Part`] order, whichever order they are asked for in.
async fn what_is_written_is_read_back(backend: &dyn Backend) {
    let mut changes = backend.changes();
    changes.borrow_and_update();
    put(backend, 1, 0, &[(StateCert, "s1"), (VidCommon, "v1")]).await;
    put(backend, 4, 0, &[]).await;
    assert!(changes.has_changed().unwrap(), "a write changes `changes`");

    let read = |height, parts| backend.read(h(height), parts);
    assert_eq!(
        read(1, &[StateCert, Cert2, VidCommon]).await.unwrap(),
        Some((
            bytes("item-1"),
            vec![(VidCommon, bytes("v1")), (StateCert, bytes("s1"))]
        ))
    );
    assert_eq!(
        read(1, &[VidCommon]).await.unwrap(),
        Some((bytes("item-1"), vec![(VidCommon, bytes("v1"))]))
    );
    assert_eq!(read(1, &[]).await.unwrap(), Some((bytes("item-1"), vec![])));
    assert_eq!(
        read(4, &Part::ALL).await.unwrap(),
        Some((bytes("item-4"), vec![]))
    );
    assert_eq!(read(2, &Part::ALL).await.unwrap(), None);
    let bounds = backend.bounds().await.unwrap();
    assert_eq!(bounds.newest, Some(h(4)));
}

/// Parts of a height without an item are kept but not read until the item comes.
async fn parts_wait_for_their_item(backend: &dyn Backend) {
    let parts = vec![(StateCert, bytes("s2"))];
    backend.put(h(2), None, parts).await.unwrap();
    assert_eq!(backend.read(h(2), &[StateCert]).await.unwrap(), None);
    put(backend, 2, 0, &[]).await;
    assert_eq!(part(backend, 2, StateCert).await, Some(bytes("s2")));
}

async fn an_empty_part_is_present(backend: &dyn Backend) {
    put(backend, 0, 0, &[]).await;
    put(backend, 1, 0, &[]).await;
    let parts = vec![(CertsKnown, Bytes::new())];
    backend.put(h(0), None, parts).await.unwrap();
    assert_eq!(part(backend, 0, CertsKnown).await, Some(Bytes::new()));
    let missing = backend.missing(Missing::Part(CertsKnown), h(0)..h(10), 10, OldestFirst);
    assert_eq!(missing.await.unwrap(), vec![h(1)..h(2)]);
}

/// A key finds the earliest height it matches.
///
/// Blocks with the same payload share a payload commitment. A time finds the newest block before
/// it.
async fn a_key_finds_its_height(backend: &dyn Backend) {
    put(backend, 5, 1, &[]).await;
    put(backend, 1, 1, &[]).await;
    put(backend, 4, 0, &[]).await;
    let find = |lookup| async move { backend.find(&lookup).await };
    assert_eq!(
        find(Lookup::BlockHash(Commitment::from_raw(raw(4))))
            .await
            .unwrap(),
        Some(h(4))
    );
    assert_eq!(
        find(Lookup::Header(Commitment::from_raw(raw(5))))
            .await
            .unwrap(),
        Some(h(5))
    );
    assert_eq!(
        find(Lookup::Payload(payload_commitment(1))).await.unwrap(),
        Some(h(1))
    );
    assert_eq!(
        find(Lookup::BlockHash(Commitment::from_raw(raw(9))))
            .await
            .unwrap(),
        None
    );
    assert_eq!(find(Lookup::Before(at(1.0))).await.unwrap(), None);
    assert_eq!(find(Lookup::Before(at(5.0))).await.unwrap(), Some(h(4)));
    assert_eq!(
        find(Lookup::Before(at(5.5))).await.unwrap(),
        Some(h(5)),
        "a block from a whole second before"
    );
    assert_eq!(find(Lookup::Before(at(100.0))).await.unwrap(), Some(h(5)));
}

/// A range reads the items of its heights in height order, with the parts asked for, without the
/// heights that have none or are before the floor.
async fn a_range_reads_its_items_in_height_order(backend: &dyn Backend) {
    for height in [5, 2, 8, 3] {
        put(backend, height, 0, &[(VidCommon, "v"), (Cert2, "c")]).await;
    }
    let heights = |start, end| async move {
        let reads = backend.read_range(h(start)..h(end), &[], UNLIMITED);
        let reads = reads.await.unwrap();
        for read in &reads {
            assert_eq!(read.item, row(*read.height, 0).item);
            assert_eq!(read.parts, vec![]);
        }
        reads.iter().map(|read| *read.height).collect::<Vec<_>>()
    };
    assert_eq!(heights(0, 10).await, [2, 3, 5, 8]);
    assert_eq!(heights(3, 8).await, [3, 5], "the end is not in the range");
    assert_eq!(heights(9, 20).await, [0u64; 0]);
    assert_eq!(heights(8, 3).await, [0u64; 0], "an empty range");

    let reads = backend.read_range(h(3)..h(4), &[Cert2, StateCert], UNLIMITED);
    assert_eq!(
        reads.await.unwrap(),
        [Read {
            height: h(3),
            item: row(3, 0).item,
            parts: vec![(Cert2, bytes("c"))],
        }]
    );

    backend.prune_below(h(3)).await.unwrap();
    assert_eq!(heights(0, 10).await, [3, 5, 8]);
}

/// A range read ends after as many items as its limit allows, or with the item that brings the
/// bytes to its limit, and always holds the first item. An index counts no bytes, since it reads
/// as an empty part.
async fn a_range_read_ends_at_its_limit(backend: &dyn Backend) {
    for height in 0..5 {
        put(backend, height, 0, &[(Cert2, "certificate")]).await;
    }
    let heights = |parts: &'static [Part], heights, bytes| async move {
        let limit = Limit { heights, bytes };
        let reads = backend.read_range(h(0)..h(5), parts, limit);
        let reads = reads.await.unwrap();
        reads.iter().map(|read| *read.height).collect::<Vec<_>>()
    };
    let item = row(0, 0).item.len() as u64;
    let with_cert = item + "certificate".len() as u64;
    assert_eq!(heights(&[], 2, u64::MAX).await, [0, 1]);
    assert_eq!(heights(&[], 10, 2 * item).await, [0, 1]);
    assert_eq!(heights(&[], 10, 2 * item + 1).await, [0, 1, 2]);
    assert_eq!(heights(&[Cert2], 10, 2 * with_cert).await, [0, 1]);
    assert_eq!(heights(&[Cert2], 10, with_cert + 1).await, [0, 1]);
    assert_eq!(
        heights(&[], 10, with_cert + 1).await,
        [0, 1, 2],
        "only the parts asked for count"
    );
    assert_eq!(
        heights(&[Cert2], 10, 1).await,
        [0],
        "the first comes whatever its size"
    );
    assert_eq!(heights(&[Cert2], 10, 0).await, [0]);

    let large = index(&[1; 100], &[(7, 100, 100)]);
    backend
        .put(h(5), Some(row(5, 0)), vec![large])
        .await
        .unwrap();
    put(backend, 6, 0, &[]).await;
    let limit = Limit {
        heights: 10,
        bytes: item + 1,
    };
    let reads = backend
        .read_range(h(5)..h(7), &[Index], limit)
        .await
        .unwrap();
    assert_eq!(reads.len(), 2, "the index counts no bytes");
    assert_eq!(reads[0].parts, vec![(Index, Bytes::new())]);
}

/// A `Certificate2` lookup finds the earliest height from its start on with the certificate and
/// an item.
///
/// Pruned heights hold neither.
async fn a_certificate_finds_the_earliest_decided_height(backend: &dyn Backend) {
    put(backend, 2, 0, &[(Cert2, "c2")]).await;
    put(backend, 3, 0, &[(StateCert, "s3")]).await;
    backend
        .put(h(5), None, vec![(Cert2, bytes("c5"))])
        .await
        .unwrap();
    put(backend, 7, 0, &[(Cert2, "c7")]).await;
    put(backend, 9, 0, &[]).await;
    let find = |from| async move { backend.find(&Lookup::Cert2From(h(from))).await.unwrap() };
    assert_eq!(find(0).await, Some(h(2)));
    assert_eq!(find(2).await, Some(h(2)));
    assert_eq!(find(3).await, Some(h(7)), "height 5 has no item");
    assert_eq!(find(8).await, None);

    backend.prune_below(h(3)).await.unwrap();
    assert_eq!(find(0).await, Some(h(7)));
}

/// Missing heights come as ranges, cut to the window asked for.
///
/// A gap of items at the start counts, and heights from the newest item on miss no item. A height
/// without an item misses no part.
async fn missing_heights_come_as_ranges(backend: &dyn Backend) {
    put(backend, 2, 0, &[(StateCert, "s2"), (VidCommon, "v2")]).await;
    put(backend, 3, 0, &[(StateCert, "s3")]).await;
    put(backend, 4, 0, &[(StateCert, "s4")]).await;
    put(backend, 6, 0, &[]).await;
    put(backend, 9, 0, &[(StateCert, "s9")]).await;
    put(backend, 10, 0, &[]).await;

    let missing = |what, within: Range<u64>, limit, order| {
        backend.missing(what, h(within.start)..h(within.end), limit, order)
    };
    let all = 0..u64::MAX;
    let items = vec![h(0)..h(2), h(5)..h(6), h(7)..h(9)];
    let item = Missing::Item;
    assert_eq!(
        missing(item, all.clone(), 10, OldestFirst).await.unwrap(),
        items
    );
    assert_eq!(
        missing(item, all.clone(), 1, OldestFirst).await.unwrap(),
        items[..1]
    );
    assert_eq!(
        missing(item, all.clone(), 2, NewestFirst).await.unwrap(),
        vec![h(7)..h(9), h(5)..h(6)]
    );
    assert_eq!(
        missing(item, 1..8, 10, OldestFirst).await.unwrap(),
        vec![h(1)..h(2), h(5)..h(6), h(7)..h(8)]
    );
    assert!(
        missing(item, 9..20, 10, OldestFirst)
            .await
            .unwrap()
            .is_empty()
    );

    let vid = Missing::Part(VidCommon);
    assert_eq!(
        missing(vid, all.clone(), 10, OldestFirst).await.unwrap(),
        vec![h(3)..h(5), h(6)..h(7), h(9)..h(11)]
    );
    assert_eq!(
        missing(vid, 4..10, 10, OldestFirst).await.unwrap(),
        vec![h(4)..h(5), h(6)..h(7), h(9)..h(10)]
    );
    assert_eq!(
        missing(vid, all.clone(), 2, NewestFirst).await.unwrap(),
        vec![h(9)..h(11), h(6)..h(7)]
    );
    assert_eq!(
        missing(Missing::Part(StateCert), all, 10, OldestFirst)
            .await
            .unwrap(),
        vec![h(6)..h(7), h(10)..h(11)]
    );
}

async fn writing_again_fills_only_what_is_missing(backend: &dyn Backend) {
    put(backend, 1, 0, &[(StateCert, "s1")]).await;
    let mut other = row(1, 0);
    other.item = bytes("other");
    let parts = vec![(StateCert, bytes("other")), (VidCommon, bytes("v1"))];
    backend.put(h(1), Some(other), parts).await.unwrap();
    assert_eq!(
        backend.read(h(1), &[StateCert, VidCommon]).await.unwrap(),
        Some((
            bytes("item-1"),
            vec![(VidCommon, bytes("v1")), (StateCert, bytes("s1"))]
        ))
    );
}

/// Pruning deletes and refuses what is before the floor.
///
/// The floor only rises.
async fn pruning_deletes_and_refuses_what_is_before_the_floor(backend: &dyn Backend) {
    put(backend, 1, 0, &[(StateCert, "s1")]).await;
    put(backend, 2, 0, &[(StateCert, "s2")]).await;
    let mut changes = backend.changes();
    changes.borrow_and_update();
    backend.prune_below(h(2)).await.unwrap();
    assert!(changes.has_changed().unwrap(), "pruning changes `changes`");
    assert_eq!(backend.bounds().await.unwrap().floor, h(2));
    assert_eq!(backend.read(h(1), &Part::ALL).await.unwrap(), None);
    assert_eq!(part(backend, 2, StateCert).await, Some(bytes("s2")));

    put(backend, 1, 0, &[(StateCert, "s1")]).await;
    assert_eq!(backend.read(h(1), &Part::ALL).await.unwrap(), None);

    backend.prune_below(h(1)).await.unwrap();
    let bounds = backend.bounds().await.unwrap();
    assert_eq!(bounds.floor, h(2), "the floor only rises");
}

/// A gap the floor is in counts from the floor, and filling the gap leaves none.
async fn gaps_start_at_the_floor(backend: &dyn Backend) {
    put(backend, 1, 0, &[]).await;
    put(backend, 8, 0, &[]).await;
    let gaps = || backend.missing(Missing::Item, h(0)..h(u64::MAX), 10, OldestFirst);
    backend.prune_below(h(3)).await.unwrap();
    assert_eq!(gaps().await.unwrap(), vec![h(3)..h(8)]);
    backend.prune_below(h(7)).await.unwrap();
    assert_eq!(gaps().await.unwrap(), vec![h(7)..h(8)]);
    put(backend, 7, 0, &[]).await;
    assert!(gaps().await.unwrap().is_empty());
}

/// Items and parts fill gaps in any order.
///
/// A part counts once its item comes.
async fn gaps_fill_in_any_order(backend: &dyn Backend) {
    let missing = |what| backend.missing(what, h(0)..h(u64::MAX), 10, OldestFirst);
    let vid = Missing::Part(VidCommon);
    put(backend, 3, 0, &[(VidCommon, "v3")]).await;
    put(backend, 1, 0, &[]).await;
    backend
        .put(h(0), None, vec![(VidCommon, bytes("v0"))])
        .await
        .unwrap();
    assert_eq!(
        missing(Missing::Item).await.unwrap(),
        vec![h(0)..h(1), h(2)..h(3)]
    );
    assert_eq!(missing(vid).await.unwrap(), vec![h(1)..h(2)]);

    put(backend, 0, 0, &[]).await;
    assert_eq!(missing(Missing::Item).await.unwrap(), vec![h(2)..h(3)]);
    assert_eq!(missing(vid).await.unwrap(), vec![h(1)..h(2)]);

    put(backend, 2, 0, &[(VidCommon, "v2")]).await;
    assert!(missing(Missing::Item).await.unwrap().is_empty());
    assert_eq!(missing(vid).await.unwrap(), vec![h(1)..h(2)]);

    backend
        .put(h(1), None, vec![(VidCommon, bytes("v1"))])
        .await
        .unwrap();
    assert!(missing(vid).await.unwrap().is_empty());
}

/// The index reads as an empty part, and the first one written is kept.
async fn the_index_is_an_empty_part(backend: &dyn Backend) {
    put(backend, 1, 0, &[]).await;
    backend
        .put(h(2), Some(row(2, 0)), vec![index(b"a", &[(7, 1, 1)])])
        .await
        .unwrap();
    let missing = || backend.missing(Missing::Part(Index), h(0)..h(10), 10, OldestFirst);
    assert_eq!(missing().await.unwrap(), vec![h(1)..h(2)]);
    assert_eq!(part(backend, 2, Index).await, Some(Bytes::new()));
    assert_eq!(part(backend, 1, Index).await, None);

    for hash in *b"bx" {
        let parts = vec![index(&[hash], &[(7, 1, 1)])];
        backend.put(h(1), None, parts).await.unwrap();
    }
    assert!(missing().await.unwrap().is_empty());
    let position = |hash| found(backend, hash);
    assert_eq!(position(tx(b'b')).await.unwrap(), Some((h(1), 0)));
    assert_eq!(position(tx(b'x')).await.unwrap(), None, "the first is kept");
}

async fn the_index_finds_transactions_and_counts_them(backend: &dyn Backend) {
    let parts = vec![index(b"abc", &[(7, 2, 20), (9, 1, 5)])];
    backend.put(h(10), Some(row(10, 0)), parts).await.unwrap();
    put(backend, 11, 0, &[]).await;
    let parts = vec![index(b"d", &[(7, 1, 8)])];
    backend.put(h(11), None, parts).await.unwrap();
    // A transaction that height 10 holds too.
    let parts = vec![index(b"b", &[(9, 1, 4)])];
    backend.put(h(12), Some(row(12, 0)), parts).await.unwrap();

    let position = |hash| found(backend, hash);
    assert_eq!(
        position(tx(b'b')).await.unwrap(),
        Some((h(10), 1)),
        "the earliest"
    );
    assert_eq!(position(tx(b'd')).await.unwrap(), Some((h(11), 0)));
    assert_eq!(position(tx(b'e')).await.unwrap(), None);
    let totals = |from, to, namespace: Option<u64>| {
        backend.totals(h(from)..=h(to), namespace.map(NamespaceId))
    };
    let of = |transactions, bytes| RangeTotals {
        totals: Totals {
            transactions,
            bytes,
        },
        refused: 0,
    };
    assert_eq!(totals(10, 12, None).await.unwrap(), of(5, 37));
    assert_eq!(totals(11, 12, Some(7)).await.unwrap(), of(1, 8));
    assert_eq!(totals(10, 12, Some(9)).await.unwrap(), of(2, 9));
    assert_eq!(totals(10, 12, Some(8)).await.unwrap(), of(0, 0));
    assert_eq!(totals(13, u64::MAX, None).await.unwrap(), of(0, 0));
    assert_eq!(totals(12, 10, None).await.unwrap(), of(0, 0), "inverted");

    backend.prune_below(h(11)).await.unwrap();
    assert_eq!(position(tx(b'a')).await.unwrap(), None, "pruned");
    assert_eq!(position(tx(b'b')).await.unwrap(), Some((h(12), 0)));
    assert_eq!(totals(0, u64::MAX, None).await.unwrap(), of(2, 12));
}

/// An index counts once its height has an item.
///
/// Until then its transactions are neither found nor counted.
async fn an_index_counts_once_its_item_comes(backend: &dyn Backend) {
    let parts = vec![index(b"a", &[(7, 1, 3)])];
    backend.put(h(1), None, parts).await.unwrap();
    let position = || found(backend, tx(b'a'));
    let totals = |namespace: Option<u64>| backend.totals(h(0)..=h(9), namespace.map(NamespaceId));
    assert_eq!(position().await.unwrap(), None);
    assert_eq!(totals(None).await.unwrap(), RangeTotals::default());
    assert_eq!(totals(Some(7)).await.unwrap(), RangeTotals::default());

    put(backend, 1, 0, &[]).await;
    assert_eq!(position().await.unwrap(), Some((h(1), 0)));
    let of = RangeTotals {
        totals: Totals {
            transactions: 1,
            bytes: 3,
        },
        refused: 0,
    };
    assert_eq!(totals(None).await.unwrap(), of);
    assert_eq!(totals(Some(7)).await.unwrap(), of);
}

/// A refused index completes its height and counts apart in the totals of any namespace.
async fn a_refused_index_counts_apart(backend: &dyn Backend) {
    let refused = PayloadIndex {
        refused: Some(IndexRefusal::OverlappingTransactions),
        ..Default::default()
    };
    let refused = (Index, store_api::encoding::encode(&refused).unwrap());
    backend
        .put(h(1), Some(row(1, 0)), vec![refused])
        .await
        .unwrap();
    let parts = vec![index(b"a", &[(7, 1, 3)])];
    backend.put(h(2), Some(row(2, 1)), parts).await.unwrap();
    let missing = backend.missing(Missing::Part(Index), h(0)..h(9), 10, OldestFirst);
    assert_eq!(missing.await.unwrap(), vec![]);
    let totals = |namespace: Option<u64>| backend.totals(h(0)..=h(9), namespace.map(NamespaceId));
    let counted = |transactions, bytes| RangeTotals {
        totals: Totals {
            transactions,
            bytes,
        },
        refused: 1,
    };
    assert_eq!(totals(None).await.unwrap(), counted(1, 3));
    assert_eq!(totals(Some(7)).await.unwrap(), counted(1, 3));
    assert_eq!(totals(Some(8)).await.unwrap(), counted(0, 0));
    assert_eq!(totals(Some(u64::MAX)).await.unwrap(), counted(0, 0));
    let only_second = backend.totals(h(2)..=h(2), None).await.unwrap();
    assert_eq!(only_second.refused, 0);
}

/// A write with an index that does not decode, or whose ranges do not match its transactions,
/// writes nothing.
///
/// Neither its row nor its other parts are kept.
async fn a_write_with_a_bad_index_writes_nothing(backend: &dyn Backend) {
    let parts = vec![(VidCommon, bytes("v1")), (Index, bytes("not an index"))];
    let write = backend.put(h(1), Some(row(1, 0)), parts);
    assert!(write.await.is_err());
    assert_eq!(backend.read(h(1), &Part::ALL).await.unwrap(), None);

    // An index whose ranges do not match its transactions.
    let (_, data) = index(b"ab", &[(7, 2, 20)]);
    let mut short: PayloadIndex = store_api::encoding::decode(&data).unwrap();
    short.ranges.pop();
    let data = store_api::encoding::encode(&short).unwrap();
    let parts = vec![(VidCommon, bytes("v1")), (Index, data)];
    let write = backend.put(h(1), Some(row(1, 0)), parts);
    assert!(write.await.is_err());
    assert_eq!(backend.read(h(1), &Part::ALL).await.unwrap(), None);
    put(backend, 1, 0, &[]).await;
    assert_eq!(
        backend.read(h(1), &Part::ALL).await.unwrap(),
        Some((bytes("item-1"), vec![]))
    );
}

/// The stored bytes of `part` of `height`.
async fn part(backend: &dyn Backend, height: u64, part: Part) -> Option<Bytes> {
    let (_, mut parts) = backend.read(h(height), &[part]).await.unwrap()?;
    Some(parts.pop()?.1)
}

/// Stores the row of `height`, with payload `payload`, and `parts`.
async fn put(backend: &dyn Backend, height: u64, payload: u64, parts: &[(Part, &str)]) {
    let parts = parts
        .iter()
        .map(|&(part, data)| (part, bytes(data)))
        .collect();
    backend
        .put(h(height), Some(row(height, payload)), parts)
        .await
        .unwrap();
}

/// The [`Part::Index`] of a payload.
///
/// Each byte `t` of `transactions` stands for a transaction whose hash is `[t; 32]`. `namespaces`
/// holds, per namespace, its id and how many transactions and bytes it holds.
pub(crate) fn index(transactions: &[u8], namespaces: &[(u64, u64, u64)]) -> (Part, Bytes) {
    let index = PayloadIndex {
        transactions: transactions.iter().map(|&t| tx(t)).collect(),
        namespaces: namespaces
            .iter()
            .map(|&(id, transactions, bytes)| {
                (
                    NamespaceId(id),
                    Totals {
                        transactions,
                        bytes,
                    },
                )
            })
            .collect(),
        total: Totals {
            transactions: transactions.len() as u64,
            bytes: namespaces.iter().map(|&(_, _, bytes)| bytes).sum(),
        },
        refused: None,
        ranges: (0..transactions.len() as u64).map(range_of).collect(),
    };
    (Index, store_api::encoding::encode(&index).unwrap())
}

/// The bytes [`index`] gives the transaction at `position`.
fn range_of(position: u64) -> Range<u64> {
    10 * position..10 * position + 1 + position
}

/// The height and position of the transaction `hash`, as [`Backend::find_transaction`] finds it.
async fn found(
    backend: &dyn Backend,
    hash: Commitment<Transaction>,
) -> anyhow::Result<Option<(BlockNumber, u64)>> {
    let place = backend.find_transaction(hash).await?;
    Ok(place.map(|place| (place.height, place.position)))
}

/// Each indexed transaction is found with its namespace, its index there, and its bytes, by hash,
/// by position, and among the transactions of its height or its namespace; and each namespace of a
/// height is counted.
async fn the_index_locates_transactions(backend: &dyn Backend) {
    let parts = vec![index(b"abc", &[(7, 2, 20), (9, 1, 5)])];
    backend.put(h(10), Some(row(10, 0)), parts).await.unwrap();
    let location = |namespace, index_in_namespace, position| TransactionLocation {
        namespace: NamespaceId(namespace),
        index_in_namespace,
        range: range_of(position),
    };
    let c = TransactionPlace {
        hash: tx(b'c'),
        height: h(10),
        position: 2,
        location: location(9, 0, 2),
    };
    assert_eq!(
        backend.find_transaction(tx(b'c')).await.unwrap(),
        Some(c.clone())
    );
    assert_eq!(backend.transaction_at(h(10), 2).await.unwrap(), Some(c));
    let b = backend.transaction_at(h(10), 1).await.unwrap().unwrap();
    assert_eq!(b.location, location(7, 1, 1));
    assert_eq!(backend.transaction_at(h(10), 3).await.unwrap(), None);
    assert_eq!(backend.transaction_at(h(11), 0).await.unwrap(), None);

    let places = |height, namespace: Option<u64>, from, limit| async move {
        let places = backend.transaction_places(h(height), namespace.map(NamespaceId), from, limit);
        let places = places.await.unwrap();
        places
            .into_iter()
            .inspect(|place| assert_eq!(place.height, h(height)))
            .map(|place| (place.position, place.location))
            .collect::<Vec<_>>()
    };
    let all = vec![
        (0, location(7, 0, 0)),
        (1, location(7, 1, 1)),
        (2, location(9, 0, 2)),
    ];
    assert_eq!(places(10, None, 0, 10).await, all);
    assert_eq!(places(10, None, 1, 1).await, all[1..2]);
    assert_eq!(places(10, None, 3, 10).await, []);
    assert_eq!(places(10, Some(7), 1, 10).await, all[1..2]);
    assert_eq!(places(10, Some(9), 0, 10).await, all[2..]);
    assert_eq!(places(10, Some(8), 0, 10).await, []);
    assert_eq!(places(10, Some(u64::MAX), 0, 10).await, []);
    assert_eq!(places(11, None, 0, 10).await, []);

    let mut totals = backend.height_totals(h(10)).await.unwrap().unwrap();
    totals.namespaces.sort_by_key(|(namespace, _)| namespace.0);
    let of = |transactions, bytes| Totals {
        transactions,
        bytes,
    };
    assert_eq!(
        totals,
        HeightTotals {
            namespaces: vec![(NamespaceId(7), of(2, 20)), (NamespaceId(9), of(1, 5))],
            refused: false,
        }
    );
    assert_eq!(backend.height_totals(h(11)).await.unwrap(), None);

    // Neither counts before the item comes.
    let parts = vec![index(b"d", &[(7, 1, 3)])];
    backend.put(h(12), None, parts).await.unwrap();
    assert_eq!(backend.transaction_at(h(12), 0).await.unwrap(), None);
    assert_eq!(places(12, None, 0, 10).await, []);
    assert_eq!(backend.height_totals(h(12)).await.unwrap(), None);
}

fn bytes(s: &str) -> Bytes {
    Bytes::from(s.to_string())
}

/// A lease is held by one holder, who may renew it, until its time runs out; leases of other
/// names are apart, and taking one announces no change.
async fn a_lease_has_one_holder_until_it_runs_out(backend: &impl Backend) {
    let changes = backend.changes();
    let short = Duration::from_millis(300);
    assert!(backend.lease("a", "one", short).await.unwrap());
    assert!(!backend.lease("a", "two", short).await.unwrap());
    assert!(backend.lease("b", "two", short).await.unwrap());
    assert!(backend.lease("a", "one", short).await.unwrap());
    tokio::time::sleep(short * 2).await;
    assert!(
        backend.lease("a", "two", short).await.unwrap(),
        "the time ran out"
    );
    assert!(!backend.lease("a", "one", short).await.unwrap());
    assert!(!changes.has_changed().unwrap());
}

/// Transactions are listed latest first by height, namespace and index in the namespace, which
/// differs from block order where a block's namespaces are not in the order of their ids, and only
/// at heights with an item.
async fn transactions_are_listed_by_rank(backend: &dyn Backend) {
    let parts = vec![index(b"abc", &[(9, 1, 5), (7, 2, 20)])];
    backend.put(h(10), Some(row(10, 0)), parts).await.unwrap();
    let parts = vec![index(b"da", &[(7, 2, 20)])];
    backend.put(h(12), Some(row(12, 1)), parts).await.unwrap();
    let parts = vec![index(b"e", &[(7, 1, 10)])];
    backend.put(h(14), None, parts).await.unwrap();

    let rank = |height, namespace, index_in_namespace| TransactionRank {
        height: h(height),
        namespace: NamespaceId(namespace),
        index_in_namespace,
    };
    let listed = |at: Option<TransactionRank>, namespace: Option<u64>, limit| async move {
        let places = backend.transactions_before(at, namespace.map(NamespaceId), limit);
        let places = places.await.unwrap();
        for pair in places.windows(2) {
            assert!(TransactionRank::of(&pair[0]) > TransactionRank::of(&pair[1]));
        }
        places
            .into_iter()
            .map(|place| (place.height.u64(), place.hash))
            .collect::<Vec<_>>()
    };
    let all = vec![
        (12, tx(b'a')),
        (12, tx(b'd')),
        (10, tx(b'a')),
        (10, tx(b'c')),
        (10, tx(b'b')),
    ];
    assert_eq!(listed(None, None, 10).await, all);
    assert_eq!(listed(None, None, 2).await, all[..2]);
    assert_eq!(listed(Some(rank(10, 7, 1)), None, 10).await, all[3..]);
    assert_eq!(listed(Some(rank(12, 5, 0)), None, 10).await, all[2..]);
    assert_eq!(listed(Some(rank(9, 99, 99)), None, 10).await, []);

    let in_7 = vec![all[0], all[1], all[3], all[4]];
    assert_eq!(listed(None, Some(7), 10).await, in_7);
    assert_eq!(listed(Some(rank(12, 5, 0)), Some(7), 10).await, in_7[2..]);
    assert_eq!(listed(Some(rank(10, 9, 0)), Some(7), 10).await, in_7[2..]);
    assert_eq!(listed(Some(rank(10, 7, 0)), Some(7), 10).await, in_7[3..]);
    assert_eq!(listed(Some(rank(0, 0, 0)), Some(7), 10).await, []);
    assert_eq!(listed(None, Some(8), 10).await, []);
    assert_eq!(listed(None, Some(u64::MAX), 10).await, []);

    let with_hash = |hash, limit| async move {
        let places = backend.transactions_with_hash(hash, limit).await.unwrap();
        places
            .into_iter()
            .map(|place| (place.height.u64(), place.position))
            .collect::<Vec<_>>()
    };
    assert_eq!(with_hash(tx(b'a'), 10).await, [(12, 1), (10, 0)]);
    assert_eq!(with_hash(tx(b'a'), 1).await, [(12, 1)]);
    assert_eq!(with_hash(tx(b'e'), 10).await, []);
    assert_eq!(with_hash(tx(b'z'), 10).await, []);
}
