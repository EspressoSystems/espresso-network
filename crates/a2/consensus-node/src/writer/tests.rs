use std::{
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use committable::{Commitment, Committable};
use consensus_api::discovery::{ServiceRecord, SignedServiceRecord, signing_bytes};
use consensus_store::{
    Batch, Entry, KeyRange, Snapshot, Store, Table,
    mem::{MemSnapshot, MemStore},
};
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestBlockPayload, TestMetadata},
    node_types::TestTypes,
    state_types::TestStateDelta,
};
use hotshot_metrics::prometheus::PrometheusMetrics;
use hotshot_new_protocol::{
    message::Proposal,
    state::StateEntry,
    storage::{ActionKind, ConsensusStorage, StorageOutput},
};
use hotshot_types::{
    data::{EpochNumber, Leaf2, VidCommitment, VidCommitment2, ViewNumber},
    message::Proposal as SignedProposal,
    signature_key::BLSPubKey,
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
    simple_vote::{LockView, QuorumData2, Vote2Data},
    traits::signature_key::SignatureKey,
    utils::BuilderCommitment,
};
use tokio::time::timeout;
use url::Url;
use vbs::version::Version;

use super::{DecidedState, Writer};
use crate::{
    payloads::{Acks, PayloadQueue, commitment},
    store::{ConsensusStore, Import, StateChange},
};

pub(crate) type TestWriter = Writer<TestTypes, FlakyStore>;

/// A block of a test chain: its proposal, its leaf, and the `Certificate1` over it.
pub(crate) struct Block {
    pub(crate) proposal: Proposal<TestTypes>,
    pub(crate) leaf: Leaf2<TestTypes>,
    pub(crate) cert1: Certificate1<TestTypes>,
}

/// `n` blocks, each at the view and height after its parent's, the first at view and height 1.
pub(crate) fn chain(n: u64) -> Vec<Block> {
    let mut justify = cert1(Commitment::from_raw([0; 32]), 0, 0);
    let mut blocks = Vec::new();
    for height in 1..=n {
        let proposal = Proposal {
            block_header: TestBlockHeader {
                block_number: height,
                payload_commitment: VidCommitment::V2(VidCommitment2::default()),
                builder_commitment: BuilderCommitment::empty(),
                metadata: TestMetadata {
                    num_transactions: 0,
                },
                timestamp: height,
                timestamp_millis: height * 1000,
                random: height,
                version: Version { major: 0, minor: 4 },
            },
            view_number: ViewNumber::new(height),
            epoch: EpochNumber::new(1),
            justify_qc: justify,
            next_epoch_justify_qc: None,
            upgrade_certificate: None,
            view_change_evidence: None,
            next_drb_result: None,
            state_cert: None,
        };
        let leaf = Leaf2::from(proposal.clone());
        let cert = cert1(leaf.commit(), height, height);
        justify = cert.clone();
        blocks.push(Block {
            proposal,
            leaf,
            cert1: cert,
        });
    }
    blocks
}

/// An unsigned `Certificate1` over `leaf_commit` at `view`, which storage does not check.
fn cert1(
    leaf_commit: Commitment<Leaf2<TestTypes>>,
    view: u64,
    height: u64,
) -> Certificate1<TestTypes> {
    let data = QuorumData2 {
        leaf_commit,
        epoch: Some(EpochNumber::new(1)),
        block_number: Some(height),
    };
    let commit = data.commit();
    Certificate1::new(data, commit, ViewNumber::new(view), None, PhantomData)
}

fn cert2(block: &Block) -> Certificate2<TestTypes> {
    let data = Vote2Data {
        leaf_commit: block.leaf.commit(),
        epoch: EpochNumber::new(1),
        block_number: block.leaf.height(),
    };
    let commit = data.commit();
    Certificate2::new(data, commit, block.leaf.view_number(), None, PhantomData)
}

fn signed(proposal: &Proposal<TestTypes>) -> SignedProposal<TestTypes, Proposal<TestTypes>> {
    let (public, private) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    SignedProposal {
        data: proposal.clone(),
        signature: BLSPubKey::sign(&private, b"proposal", public.scheme()).unwrap(),
        _pd: PhantomData,
    }
}

pub(crate) fn service_record(
    index: u64,
    epoch: u64,
    sequence: u64,
) -> SignedServiceRecord<TestTypes> {
    let (public, private) = BLSPubKey::generated_from_seed_indexed([0; 32], index);
    let record = ServiceRecord {
        epoch: EpochNumber::new(epoch),
        api_url: format!("https://node-{index}.example/").parse().unwrap(),
        sequence,
        api_key: None,
    }
    .encode();
    let signature = BLSPubKey::sign(&private, &signing_bytes(&record), public.scheme()).unwrap();
    SignedServiceRecord {
        record,
        signer: public,
        signature,
    }
}

fn state_cert(epoch: u64) -> LightClientStateUpdateCertificateV2<TestTypes> {
    LightClientStateUpdateCertificateV2 {
        epoch: EpochNumber::new(epoch),
        ..LightClientStateUpdateCertificateV2::genesis()
    }
}

/// The views of the state certificates the store holds pending.
fn pending_state_cert_views(store: &ConsensusStore<TestTypes, FlakyStore>) -> Vec<Vec<u8>> {
    table_keys(store, "pending-state-certs")
}

/// The keys of `table` in `store`, in order.
fn table_keys(store: &ConsensusStore<TestTypes, FlakyStore>, table: &str) -> Vec<Vec<u8>> {
    let table = Table::new(table).unwrap();
    let snap = store.store().snapshot().unwrap();
    snap.range(&table, &KeyRange::all())
        .unwrap()
        .map(|entry| entry.unwrap().0.to_vec())
        .collect()
}

/// A writer over an empty store that can be made to fail, with the store.
pub(crate) fn writer() -> (TestWriter, ConsensusStore<TestTypes, FlakyStore>) {
    let store = ConsensusStore::new(Arc::new(FlakyStore::default()));
    (restarted(&store), store)
}

/// A writer of `store` that starts from what `store` holds, as after a restart.
fn restarted(store: &ConsensusStore<TestTypes, FlakyStore>) -> TestWriter {
    with_queue(store, PayloadQueue::new()).0
}

/// A writer of `store` offering payloads on `queue`, which it returns.
fn with_queue(
    store: &ConsensusStore<TestTypes, FlakyStore>,
    (queue, acks): (PayloadQueue, Acks),
) -> (TestWriter, PayloadQueue) {
    let writer = Writer::new(store.clone(), &store.load().unwrap(), queue.clone(), acks);
    (writer, queue)
}

/// The outputs of everything queued, once it is durable.
async fn durable(writer: &mut TestWriter, n: usize) -> Vec<StorageOutput<TestTypes>> {
    let mut outputs = Vec::new();
    for _ in 0..n {
        let output = timeout(Duration::from_secs(5), writer.next())
            .await
            .expect("a write completes")
            .expect("the writer works");
        outputs.push(output);
    }
    outputs
}

/// Applies everything queued, by queueing a write that reports and waiting for it.
///
/// The write raises the acted view far past every view the tests use.
pub(crate) async fn settle(writer: &mut TestWriter) {
    let view = ViewNumber::new(u64::MAX / 2);
    writer.record_action(view, ActionKind::Propose);
    loop {
        if durable(writer, 1).await == [StorageOutput::Action(view, ActionKind::Propose)] {
            return;
        }
    }
}

async fn assert_nothing_more(writer: &mut TestWriter) {
    assert!(
        timeout(Duration::from_millis(100), writer.next())
            .await
            .is_err(),
        "no more outputs"
    );
}

/// A write reports exactly one completion, once it is in the store.
#[tokio::test]
async fn reports_a_write_once_it_is_durable() {
    let (mut writer, store) = writer();
    let view = ViewNumber::new(7);

    writer.record_action(view, ActionKind::Vote);

    assert_eq!(
        durable(&mut writer, 1).await,
        [StorageOutput::Action(view, ActionKind::Vote)]
    );
    let loaded = store.load().unwrap();
    assert_eq!(loaded.acted_view, Some(view));
    assert_eq!(loaded.restart_view, Some(view + 1));
    assert_nothing_more(&mut writer).await;
}

/// Writes queued while no batch is applied share one commit, and complete in order.
#[tokio::test]
async fn writes_share_one_commit() {
    let (mut writer, store) = writer();
    let block = &chain(1)[0];

    writer.append_proposal(signed(&block.proposal));
    writer.append_high_qc2(block.cert1.clone());
    writer.record_action(ViewNumber::new(1), ActionKind::Vote);

    assert_eq!(
        durable(&mut writer, 3).await,
        [
            StorageOutput::Proposal(ViewNumber::new(1), block.leaf.commit()),
            StorageOutput::HighQc(LockView::of(&block.cert1)),
            StorageOutput::Action(ViewNumber::new(1), ActionKind::Vote),
        ]
    );
    assert_eq!(store.store().batches(), 1);
}

/// A proposal is stored with the signature it arrived with, so that a restarted node serves it
/// as its leader signed it.
#[tokio::test]
async fn keeps_the_signature_of_a_proposal() {
    let (mut writer, store) = writer();
    let proposal = signed(&chain(1)[0].proposal);

    writer.append_proposal(proposal.clone());
    durable(&mut writer, 1).await;

    let loaded = store.load().unwrap();
    assert_eq!(loaded.proposals.len(), 1);
    assert_eq!(loaded.proposals[0].data, proposal.data);
    assert_eq!(loaded.proposals[0].signature, proposal.signature);
}

/// Every lock is kept until garbage collection passes its view, an earlier one than the latest
/// too, and the latest is restored as the lock. The boundary certificate only rises, and
/// survives garbage collection.
#[tokio::test]
async fn keeps_every_lock_until_gc() {
    let (mut writer, store) = writer();
    let blocks = chain(3);
    for i in [1, 0, 2] {
        writer.append_high_qc2(blocks[i].cert1.clone());
    }
    writer.append_boundary_qc2(blocks[1].cert1.clone());
    writer.append_boundary_qc2(blocks[0].cert1.clone());
    durable(&mut writer, 3).await;

    let loaded = store.load().unwrap();
    assert_eq!(loaded.locked_qc, Some(blocks[2].cert1.clone()));
    assert_eq!(
        loaded.earlier_locks,
        [blocks[0].cert1.clone(), blocks[1].cert1.clone()]
    );
    assert_eq!(loaded.boundary_qc, Some(blocks[1].cert1.clone()));

    writer.gc(ViewNumber::new(3));
    settle(&mut writer).await;
    let loaded = store.load().unwrap();
    assert_eq!(loaded.locked_qc, Some(blocks[2].cert1.clone()));
    assert!(loaded.earlier_locks.is_empty());
    assert_eq!(loaded.boundary_qc, Some(blocks[1].cert1.clone()));
}

/// Garbage collection keeps the latest lock, even when it is earlier than the collected views.
#[tokio::test]
async fn gc_keeps_the_latest_lock() {
    let (mut writer, store) = writer();
    let blocks = chain(2);
    writer.append_high_qc2(blocks[0].cert1.clone());
    writer.append_high_qc2(blocks[1].cert1.clone());
    writer.gc(ViewNumber::new(10));
    durable(&mut writer, 2).await;

    let loaded = store.load().unwrap();
    assert_eq!(loaded.locked_qc, Some(blocks[1].cert1.clone()));
    assert!(loaded.earlier_locks.is_empty());

    let mut writer = restarted(&store);
    writer.gc(ViewNumber::new(10));
    settle(&mut writer).await;
    assert_eq!(
        store.load().unwrap().locked_qc,
        Some(blocks[1].cert1.clone())
    );
}

/// A restarted writer starts from the values its store holds, and does not lower them.
#[tokio::test]
async fn a_restarted_writer_keeps_the_stored_values() {
    let (mut writer, store) = writer();
    let blocks = chain(2);
    writer.record_action(ViewNumber::new(10), ActionKind::Vote);
    writer.append_boundary_qc2(blocks[1].cert1.clone());
    writer.append_decided(
        &[blocks[1].leaf.clone()],
        &blocks[1].cert1,
        None,
        &[None],
        &[None],
    );
    durable(&mut writer, 1).await;

    let mut writer = restarted(&store);
    writer.record_action(ViewNumber::new(5), ActionKind::Vote);
    writer.append_boundary_qc2(blocks[0].cert1.clone());
    writer.append_decided(
        &[blocks[0].leaf.clone()],
        &blocks[0].cert1,
        None,
        &[None],
        &[None],
    );
    durable(&mut writer, 1).await;

    let loaded = store.load().unwrap();
    assert_eq!(loaded.acted_view, Some(ViewNumber::new(10)));
    assert_eq!(loaded.restart_view, Some(ViewNumber::new(11)));
    assert_eq!(loaded.boundary_qc, Some(blocks[1].cert1.clone()));
    assert_eq!(loaded.anchor.unwrap().leaf.height(), 2);
}

/// A decide lands in the decide log leaf by leaf, without payloads, each with the certificate
/// that certifies it, and the newest also with the one that decided it. The anchor moves to the
/// newest leaf, and a decide that fills a gap below it leaves it there.
#[tokio::test]
async fn appends_decides_to_the_decide_log() {
    let (mut writer, store) = writer();
    let blocks = chain(3);
    let cert2 = cert2(&blocks[2]);
    let mut newest = blocks[2].leaf.clone();
    newest.fill_block_payload_unchecked(TestBlockPayload::genesis());

    writer.append_decided(
        &[newest, blocks[1].leaf.clone()],
        &blocks[2].cert1,
        Some(&cert2),
        &[None, None],
        &[None, None],
    );
    writer.append_decided(
        &[blocks[0].leaf.clone()],
        &blocks[0].cert1,
        None,
        &[None],
        &[None],
    );
    settle(&mut writer).await;

    let log = store.decided_from(0, 10).unwrap();
    let heights: Vec<_> = log.iter().map(|entry| entry.leaf.height()).collect();
    assert_eq!(heights, [1, 2, 3]);
    assert_eq!(log[1].cert1, blocks[2].proposal.justify_qc);
    assert_eq!(log[1].cert2, None);
    assert_eq!(log[2].cert1, blocks[2].cert1);
    assert_eq!(log[2].cert2, Some(cert2.clone()));
    assert!(
        log.iter()
            .all(|entry| entry.leaf.block_payload_ref().is_none())
    );
    let anchor = store.load().unwrap().anchor.unwrap();
    assert_eq!(anchor.leaf.height(), 3);
    assert!(anchor.leaf.block_payload_ref().is_none());
    assert_eq!(anchor.cert2, Some(cert2));
}

/// Each decide log entry carries what the writer's [`DecidedState`] makes of its leaf's state,
/// and nothing for a leaf whose state this node does not have.
#[tokio::test]
async fn gives_each_entry_the_state_of_its_leaf() {
    let (writer, store) = writer();
    let mut writer = writer.with_decided_state(Arc::new(HeightState));
    let blocks = chain(3);
    let state = |block: &Block| state_entry(&block.leaf, true);
    let without_delta = state_entry(&blocks[0].leaf, false);

    writer.append_decided(
        &[blocks[2].leaf.clone(), blocks[1].leaf.clone()],
        &blocks[2].cert1,
        None,
        &[None, None],
        &[Some(&state(&blocks[2])), None],
    );
    writer.append_decided(
        &[blocks[0].leaf.clone()],
        &blocks[0].cert1,
        None,
        &[None],
        &[Some(&without_delta)],
    );
    settle(&mut writer).await;

    let states: Vec<_> = store
        .decided_from(0, 10)
        .unwrap()
        .into_iter()
        .map(|entry| entry.state)
        .collect();
    assert_eq!(states, [None, None, Some(HeightState::of(3))]);
}

/// Without a [`DecidedState`], the decide log entries carry no state.
#[tokio::test]
async fn gives_entries_no_state_without_a_decided_state() {
    let (mut writer, store) = writer();
    let block = &chain(1)[0];
    writer.append_decided(
        std::slice::from_ref(&block.leaf),
        &block.cert1,
        None,
        &[None],
        &[Some(&state_entry(&block.leaf, true))],
    );
    settle(&mut writer).await;
    assert_eq!(store.decided_from(0, 10).unwrap()[0].state, None);
}

/// A [`DecidedState`] that gives a leaf with a delta its height as its frontier.
struct HeightState;

impl HeightState {
    fn of(height: u64) -> StateChange {
        StateChange {
            frontier: height.to_le_bytes().to_vec(),
            ..StateChange::default()
        }
    }
}

impl DecidedState<TestTypes> for HeightState {
    fn state(&self, leaf: &Leaf2<TestTypes>, entry: &StateEntry<TestTypes>) -> Option<StateChange> {
        entry.delta.as_ref()?;
        Some(Self::of(leaf.height()))
    }
}

/// The state after `leaf`, with a delta if this node validated it.
fn state_entry(leaf: &Leaf2<TestTypes>, validated: bool) -> StateEntry<TestTypes> {
    StateEntry {
        state: Arc::default(),
        delta: validated.then(|| Arc::new(TestStateDelta {})),
        leaf: leaf.clone(),
    }
}

/// Once the decide log holds more heights than it may, the writer drops its oldest entries.
#[tokio::test]
async fn trims_the_decide_log_to_its_heights() {
    let (writer, store) = writer();
    let mut writer = writer.with_decide_log_heights(2);
    for block in chain(4) {
        writer.append_decided(
            std::slice::from_ref(&block.leaf),
            &block.cert1,
            None,
            &[None],
            &[None],
        );
        settle(&mut writer).await;
    }

    let heights: Vec<_> = store
        .decided_from(0, 10)
        .unwrap()
        .iter()
        .map(|entry| entry.leaf.height())
        .collect();
    assert_eq!(heights, [3, 4]);
}

/// A decide with more leaves than the decide log holds keeps only the latest, also when the
/// store held no entries before.
#[tokio::test]
async fn trims_entries_of_the_same_batch() {
    let (writer, store) = writer();
    let mut writer = writer.with_decide_log_heights(2);
    let blocks = chain(4);
    let leaves: Vec<_> = blocks
        .iter()
        .rev()
        .map(|block| block.leaf.clone())
        .collect();
    writer.append_decided(
        &leaves,
        &blocks[3].cert1,
        None,
        &[const { None }; 4],
        &[None; 4],
    );
    settle(&mut writer).await;

    let heights: Vec<_> = store
        .decided_from(0, 10)
        .unwrap()
        .iter()
        .map(|entry| entry.leaf.height())
        .collect();
    assert_eq!(heights, [3, 4]);
}

/// A decided epoch root carries its state certificate in the decide log, whether the certificate
/// was written in an earlier batch or in the decide's own, and the certificate counts as decided.
#[tokio::test]
async fn decides_state_certificates() {
    let (mut writer, store) = writer();
    let blocks = chain(2);

    writer.append_state_cert(blocks[0].leaf.view_number(), state_cert(2));
    settle(&mut writer).await;
    let mut writer = restarted(&store);
    writer.append_state_cert(blocks[1].leaf.view_number(), state_cert(3));
    writer.append_decided(
        &[blocks[1].leaf.clone(), blocks[0].leaf.clone()],
        &blocks[1].cert1,
        None,
        &[None, None],
        &[None, None],
    );
    settle(&mut writer).await;

    let log = store.decided_from(0, 10).unwrap();
    assert_eq!(log[0].state_cert, Some(state_cert(2)));
    assert_eq!(log[1].state_cert, Some(state_cert(3)));
    assert_eq!(store.load().unwrap().state_cert, Some(state_cert(3)));
    assert!(pending_state_cert_views(&store).is_empty());
    assert_eq!(
        table_keys(&store, "state-certs"),
        [3u64.to_be_bytes().to_vec()]
    );
}

/// A decide that skips an epoch root leaves its state certificate to the decide that fills the
/// gap, also when both are in one batch.
#[tokio::test]
async fn a_gap_fill_decide_finds_its_state_certificate() {
    let (mut writer, store) = writer();
    let blocks = chain(2);

    writer.append_state_cert(blocks[0].leaf.view_number(), state_cert(2));
    writer.append_decided(
        std::slice::from_ref(&blocks[1].leaf),
        &blocks[1].cert1,
        None,
        &[None],
        &[None],
    );
    writer.append_decided(
        std::slice::from_ref(&blocks[0].leaf),
        &blocks[0].cert1,
        None,
        &[None],
        &[None],
    );
    settle(&mut writer).await;

    let log = store.decided_from(0, 10).unwrap();
    assert_eq!(log[0].state_cert, Some(state_cert(2)));
    assert_eq!(store.load().unwrap().state_cert, Some(state_cert(2)));
}

/// Only the state certificate of a decided epoch root counts as decided: that of a competing
/// root of the same epoch, proposed later, stays pending until garbage collection.
#[tokio::test]
async fn decides_only_the_state_certificates_of_decided_leaves() {
    let (mut writer, store) = writer();
    let blocks = chain(2);
    let decided = state_cert(2);
    let competing = LightClientStateUpdateCertificateV2 {
        auth_root: [1; 32].into(),
        ..state_cert(2)
    };

    writer.append_state_cert(blocks[0].leaf.view_number(), decided.clone());
    settle(&mut writer).await;
    writer.append_state_cert(blocks[1].leaf.view_number(), competing);
    writer.append_decided(
        std::slice::from_ref(&blocks[0].leaf),
        &blocks[0].cert1,
        None,
        &[None],
        &[None],
    );
    settle(&mut writer).await;

    assert_eq!(store.load().unwrap().state_cert, Some(decided));
    assert_eq!(pending_state_cert_views(&store).len(), 1);
    writer.gc(ViewNumber::new(3));
    settle(&mut writer).await;
    assert!(pending_state_cert_views(&store).is_empty());
}

/// A validator's newer record replaces its older one of the same epoch, and records of dropped
/// epochs are gone.
#[tokio::test]
async fn keeps_service_records_per_epoch() {
    let (mut writer, store) = writer();
    for record in [
        service_record(0, 1, 1),
        service_record(0, 2, 1),
        service_record(0, 2, 2),
        service_record(1, 2, 1),
    ] {
        writer.append_service_record(&record);
    }
    settle(&mut writer).await;
    assert_eq!(store.load().unwrap().service_records.len(), 3);

    writer.drop_service_records(EpochNumber::new(2));
    settle(&mut writer).await;
    let mut records = store.load().unwrap().service_records;
    let mut expected = vec![service_record(0, 2, 2), service_record(1, 2, 1)];
    records.sort_by_key(|record| record.signer.to_bytes());
    expected.sort_by_key(|record| record.signer.to_bytes());
    assert_eq!(records, expected);
}

/// The API services catchup asks are those of the records of every stored epoch, each once.
#[tokio::test]
async fn names_the_api_services_of_every_stored_epoch() {
    let (mut writer, store) = writer();
    assert!(store.api_service_urls().unwrap().is_empty());
    for record in [
        service_record(0, 1, 1),
        service_record(1, 1, 1),
        service_record(0, 2, 1),
        service_record(2, 3, 1),
    ] {
        writer.append_service_record(&record);
    }
    settle(&mut writer).await;
    let mut urls = store.api_service_urls().unwrap();
    urls.sort();
    let expected: Vec<Url> = (0..3)
        .map(|index| format!("https://node-{index}.example/").parse().unwrap())
        .collect();
    assert_eq!(urls, expected);
}

/// More writes queued behind a stalled batch than the writer holds stop it, and nothing is
/// written after the stalled batch.
#[tokio::test]
async fn stops_when_too_many_writes_queue() {
    let (writer, store) = writer();
    let mut writer = writer.with_max_pending(3);
    store.store().stall(true);
    writer.record_action(ViewNumber::new(1), ActionKind::Vote);
    assert!(
        timeout(Duration::from_millis(100), writer.next())
            .await
            .is_err(),
        "the batch stalls"
    );

    for view in 2..4 {
        writer.record_action(ViewNumber::new(view), ActionKind::Vote);
    }
    let result = timeout(Duration::from_secs(5), writer.next())
        .await
        .unwrap();
    assert!(matches!(result, Err(super::WriterError::Full(_))));

    store.store().stall(false);
    timeout(Duration::from_secs(5), writer.flush())
        .await
        .unwrap();
    // The stalled batch is still applied on its blocking thread.
    while store.store().batches() == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(store.store().batches(), 1);
    assert_eq!(
        store.load().unwrap().acted_view,
        Some(ViewNumber::new(1)),
        "only the stalled batch lands"
    );
}

/// Repeated garbage collection and service record drops behind a batch count as one write each,
/// since only the latest matters.
#[tokio::test]
async fn coalesces_garbage_collection() {
    let (writer, store) = writer();
    let mut writer = writer.with_max_pending(3);
    store.store().stall(true);
    writer.record_action(ViewNumber::new(1), ActionKind::Propose);
    assert!(
        timeout(Duration::from_millis(100), writer.next())
            .await
            .is_err(),
        "the batch stalls"
    );

    for view in 1..10 {
        writer.gc(ViewNumber::new(view));
        writer.drop_service_records(EpochNumber::new(view));
    }
    assert!(
        timeout(Duration::from_millis(100), writer.next())
            .await
            .is_err(),
        "the writer waits for the stalled batch"
    );
    store.store().stall(false);
    settle(&mut writer).await;
}

/// A decide counts as one write, however many leaves it has: a long one queued behind a batch
/// does not stop the writer.
#[tokio::test]
async fn counts_a_decide_as_one_write() {
    let (writer, store) = writer();
    // The decide, its anchor and the write `settle` adds take 4; counting leaves, they take 7.
    let mut writer = writer.with_max_pending(4);
    store.store().stall(true);
    writer.record_action(ViewNumber::new(1), ActionKind::Propose);
    assert!(
        timeout(Duration::from_millis(100), writer.next())
            .await
            .is_err(),
        "the batch stalls"
    );

    let blocks = chain(4);
    let leaves: Vec<_> = blocks
        .iter()
        .rev()
        .map(|block| block.leaf.clone())
        .collect();
    writer.append_decided(
        &leaves,
        &blocks[3].cert1,
        None,
        &[const { None }; 4],
        &[None; 4],
    );
    assert!(
        timeout(Duration::from_millis(100), writer.next())
            .await
            .is_err(),
        "the decide waits for the stalled batch"
    );
    store.store().stall(false);
    settle(&mut writer).await;

    assert_eq!(store.decided_from(0, 10).unwrap().len(), 4);
}

/// A batch the store fails to apply stops the writer: whether it is on disk is unknown.
#[tokio::test]
async fn stops_when_a_batch_fails() {
    let (mut writer, store) = writer();
    store.store().fail(true);

    writer.record_action(ViewNumber::new(1), ActionKind::Vote);

    let result = timeout(Duration::from_secs(5), writer.next())
        .await
        .unwrap();
    assert!(matches!(result, Err(super::WriterError::Store(_))));

    store.store().fail(false);
    writer.record_action(ViewNumber::new(2), ActionKind::Vote);
    timeout(Duration::from_secs(5), writer.flush())
        .await
        .unwrap();
    assert_eq!(
        store.load().unwrap().acted_view,
        None,
        "nothing is written after a failure"
    );
}

/// Shutdown applies what is queued, and finishes when nothing is.
#[tokio::test]
async fn flush_applies_the_queued_writes() {
    let (mut writer, store) = writer();
    writer.record_action(ViewNumber::new(3), ActionKind::Vote);
    timeout(Duration::from_secs(5), writer.flush())
        .await
        .unwrap();
    assert_eq!(store.load().unwrap().acted_view, Some(ViewNumber::new(3)));

    let (writer, _) = self::writer();
    timeout(Duration::from_secs(5), writer.flush())
        .await
        .unwrap();
}

/// The first open takes over the state of the storage this store replaces, and later opens do
/// not import again.
#[tokio::test]
async fn imports_on_the_first_open_only() {
    let block = &chain(1)[0];
    let import = || Import {
        proposals: vec![signed(&block.proposal)],
        locked_qc: Some(block.cert1.clone()),
        boundary_qc: None,
        acted_view: Some(ViewNumber::new(4)),
        restart_view: Some(ViewNumber::new(5)),
        upgrade_cert: None,
        state_cert: None,
        pending_state_certs: Vec::new(),
        anchor: None,
    };
    let store = Arc::new(FlakyStore::default());
    let (_, loaded) = ConsensusStore::<TestTypes, _>::open(store.clone(), async || Ok(import()))
        .await
        .unwrap();
    assert_eq!(loaded.locked_qc, Some(block.cert1.clone()));
    assert_eq!(loaded.acted_view, Some(ViewNumber::new(4)));

    let (consensus, _) =
        ConsensusStore::<TestTypes, _>::open(store, async || panic!("imported again"))
            .await
            .unwrap();
    assert!(
        consensus.import(import()).is_err(),
        "a second import is refused"
    );
}

/// A value of an unknown format fails the load instead of being misread.
#[tokio::test]
async fn refuses_values_of_an_unknown_format() {
    let (mut writer, store) = writer();
    writer.record_action(ViewNumber::new(3), ActionKind::Vote);
    durable(&mut writer, 1).await;
    let table = Table::new("safety").unwrap();
    let mut batch = Batch::new();
    batch.put(&table, &b"acted-view"[..], vec![2, 0]);
    store.store().apply(&batch).unwrap();

    assert!(store.load().is_err());
}

/// A payload goes to the stores through the queue, and a store's acknowledgement is persisted
/// before it is reported. The queue is full until then, and garbage collection drops the
/// acknowledgement.
#[tokio::test]
async fn persists_payload_acknowledgements() {
    let (_, store) = writer();
    let queue = PayloadQueue::with_capacity(1.try_into().unwrap());
    let (mut writer, queue) = with_queue(&store, queue);
    let mut subscription = queue.subscribe();
    let view = ViewNumber::new(3);

    writer.append_da(
        view,
        EpochNumber::new(1),
        TestBlockPayload::genesis(),
        TestMetadata {
            num_transactions: 0,
        },
        VidCommitment::V2(commitment(3)),
    );
    let offer = timeout(Duration::from_secs(5), subscription.next())
        .await
        .unwrap();
    assert_eq!((offer.view, offer.commitment), (view, commitment(3)));
    assert!(writer.is_full());

    queue.ack((view, commitment(3)));
    assert_eq!(
        durable(&mut writer, 1).await,
        [StorageOutput::Payload(view, commitment(3))]
    );
    assert!(!writer.is_full());
    assert_eq!(
        store.load().unwrap().stored_payloads,
        [(view, commitment(3))]
    );

    writer.gc(view + 1);
    settle(&mut writer).await;
    assert!(store.load().unwrap().stored_payloads.is_empty());
}

/// Each payload counts once when a store acknowledges it and once when the acknowledgement is
/// durable, also when it was offered twice, and then is forgotten.
#[tokio::test]
async fn times_the_wait_for_stored_payloads() {
    let (_, store) = writer();
    let metrics = PrometheusMetrics::default();
    let (writer, queue) = with_queue(&store, PayloadQueue::new());
    let mut writer = writer.with_metrics(&metrics);
    let view = ViewNumber::new(3);
    for _ in 0..2 {
        writer.append_da(
            view,
            EpochNumber::new(1),
            TestBlockPayload::genesis(),
            TestMetadata {
                num_transactions: 0,
            },
            VidCommitment::V2(commitment(3)),
        );
    }
    assert_eq!(count(&metrics, "payload_durable_duration"), 0);

    queue.ack((view, commitment(3)));
    assert_eq!(
        durable(&mut writer, 1).await,
        [StorageOutput::Payload(view, commitment(3))]
    );
    assert_eq!(count(&metrics, "payload_ack_duration"), 1);
    assert_eq!(count(&metrics, "payload_durable_duration"), 1);
    assert!(writer.offered.is_empty());
}

/// How many points the histogram `name` of `metrics` holds.
fn count(metrics: &PrometheusMetrics, name: &str) -> u64 {
    let text = metrics.export().unwrap();
    let prefix = format!("{name}_count ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("no {name} in {text}"))
        .parse()
        .unwrap()
}

/// A store's acknowledgement of decide log entries deletes them in the writer's next batch, and
/// returns once that batch is durable. A batch with decide log entries is announced.
#[tokio::test]
async fn deletes_acknowledged_decide_log_entries() {
    let (mut writer, store) = writer();
    let changes = store.decide_log_changes();
    for block in chain(3) {
        writer.append_decided(
            std::slice::from_ref(&block.leaf),
            &block.cert1,
            None,
            &[None],
            &[None],
        );
    }
    settle(&mut writer).await;
    assert!(changes.has_changed().unwrap(), "the decides are announced");

    let ack = tokio::spawn({
        let store = store.clone();
        async move { store.ack(std::slice::from_ref(&(1..3))).await }
    });
    while !ack.is_finished() {
        let _ = timeout(Duration::from_millis(50), writer.next()).await;
    }
    ack.await.unwrap().unwrap();

    let heights: Vec<_> = store
        .decided_from(0, 10)
        .unwrap()
        .iter()
        .map(|entry| entry.leaf.height())
        .collect();
    assert_eq!(heights, [3]);
}

/// An acknowledgement of decide log entries fails without a writer, and once the writer has
/// stopped: nothing is written after a failure.
#[tokio::test]
async fn refuses_decide_log_acknowledgements_without_a_working_writer() {
    let store = ConsensusStore::<TestTypes, _>::new(Arc::new(FlakyStore::default()));
    assert!(
        store.ack(std::slice::from_ref(&(0..1))).await.is_err(),
        "no writer"
    );

    let mut writer = restarted(&store);
    store.store().fail(true);
    writer.record_action(ViewNumber::new(1), ActionKind::Vote);
    assert!(writer.next().await.is_err());
    store.store().fail(false);
    let ack = tokio::spawn({
        let store = store.clone();
        async move { store.ack(std::slice::from_ref(&(0..1))).await }
    });
    while !ack.is_finished() {
        let _ = timeout(Duration::from_millis(50), writer.next()).await;
    }
    assert!(ack.await.unwrap().is_err(), "the writer has stopped");
}

/// A stopped writer fails acknowledgements at once, also while nothing polls it.
#[tokio::test]
async fn a_stopped_writer_fails_acknowledgements_without_being_polled() {
    let (mut writer, store) = writer();
    store.store().fail(true);
    writer.record_action(ViewNumber::new(1), ActionKind::Vote);
    assert!(writer.next().await.is_err());

    let ack = timeout(
        Duration::from_secs(5),
        store.ack(std::slice::from_ref(&(0..1))),
    )
    .await
    .expect("the acknowledgement does not wait");
    assert!(ack.is_err());
}

/// A payload acknowledgement is reported only once its batch is durable.
#[tokio::test]
async fn reports_a_payload_acknowledgement_once_durable() {
    let (_, store) = writer();
    let (mut writer, queue) = with_queue(&store, PayloadQueue::new());
    let view = ViewNumber::new(3);
    writer.append_da(
        view,
        EpochNumber::new(1),
        TestBlockPayload::genesis(),
        TestMetadata {
            num_transactions: 0,
        },
        VidCommitment::V2(commitment(3)),
    );
    store.store().stall(true);
    queue.ack((view, commitment(3)));
    assert!(
        timeout(Duration::from_millis(200), writer.next())
            .await
            .is_err(),
        "the batch with the acknowledgement stalls"
    );
    store.store().stall(false);
    assert_eq!(
        durable(&mut writer, 1).await,
        [StorageOutput::Payload(view, commitment(3))]
    );
}

/// A [`MemStore`] that fails every batch while told to, and counts the batches it applies.
#[derive(Default)]
pub(crate) struct FlakyStore {
    inner: MemStore,
    failing: AtomicBool,
    stalling: AtomicBool,
    batches: AtomicUsize,
}

impl FlakyStore {
    fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// Makes every batch wait until told otherwise.
    fn stall(&self, stalling: bool) {
        self.stalling.store(stalling, Ordering::SeqCst);
    }

    fn batches(&self) -> usize {
        self.batches.load(Ordering::SeqCst)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the store failed")]
pub(crate) struct Failed;

impl Store for FlakyStore {
    type Error = Failed;
    type Snapshot<'a> = FlakySnapshot;

    fn apply_with<T, E>(
        &self,
        f: impl FnOnce(&FlakySnapshot) -> Result<(Batch, T), E>,
    ) -> Result<T, E>
    where
        E: From<Failed>,
    {
        if self.failing.load(Ordering::SeqCst) {
            return Err(Failed.into());
        }
        while self.stalling.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let value = self
            .inner
            .apply_with(|snap| f(&FlakySnapshot(snap.clone())).map_err(Wrapped));
        match value {
            Ok(value) => {
                self.batches.fetch_add(1, Ordering::SeqCst);
                Ok(value)
            },
            Err(Wrapped(err)) => Err(err),
        }
    }

    fn snapshot(&self) -> Result<FlakySnapshot, Failed> {
        let Ok(snap) = self.inner.snapshot();
        Ok(FlakySnapshot(snap))
    }
}

/// An error of the closure passed through [`MemStore::apply_with`], which itself cannot fail.
struct Wrapped<E>(E);

impl<E> From<std::convert::Infallible> for Wrapped<E> {
    fn from(never: std::convert::Infallible) -> Self {
        match never {}
    }
}

pub(crate) struct FlakySnapshot(MemSnapshot);

impl Snapshot for FlakySnapshot {
    type Error = Failed;
    type Datum<'a> = <MemSnapshot as Snapshot>::Datum<'a>;

    fn get(&self, table: &Table, key: &[u8]) -> Result<Option<Self::Datum<'_>>, Failed> {
        let Ok(value) = self.0.get(table, key);
        Ok(value)
    }

    fn range(
        &self,
        table: &Table,
        keys: &KeyRange,
    ) -> Result<impl Iterator<Item = Entry<Self::Datum<'_>, Failed>> + Send, Failed> {
        let Ok(entries) = self.0.range(table, keys);
        Ok(entries.map(|entry| entry.map_err(|never| match never {})))
    }
}
