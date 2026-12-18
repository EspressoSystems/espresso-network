//! The single writer of the consensus store.
//!
//! Writes are queued synchronously into a batch. While one batch is applied on a blocking
//! thread, the next one fills, so that all writes made during one commit share the next commit
//! and its fsync. Each write consensus waits on names the [`StorageOutput`] that reports it
//! durable.
//!
//! Payloads go to the stores through a [`PayloadQueue`]. A store's acknowledgement is persisted
//! in the next batch before consensus learns of it, so that a restarted node knows which
//! payloads are stored. Writes from elsewhere, such as the stores' acknowledgements of the
//! decide log, join the next batch too, so that the writer is the only one writing.

use std::{
    collections::{BTreeMap, VecDeque},
    mem,
    sync::Arc,
    time::Instant,
};

use bytes::Bytes;
use consensus_api::discovery::SignedServiceRecord;
use consensus_store::{Batch, Store};
use hotshot_metrics::{Histogram, Metrics, NoMetrics};
use hotshot_new_protocol::{
    helpers::proposal_commitment,
    message::Proposal,
    state::StateEntry,
    storage::{ActionKind, ConsensusStorage, StorageOutput},
};
use hotshot_types::{
    data::{EpochNumber, Leaf2, VidCommitment, VidDisperseShare2, ViewNumber},
    message::Proposal as SignedProposal,
    simple_certificate::{
        Certificate1, Certificate2, LightClientStateUpdateCertificateV2, UpgradeCertificate,
    },
    simple_vote::LockView,
    traits::{BlockPayload, EncodeBytes, node_implementation::NodeType},
    vid::avidm_gf2::AvidmGf2Common,
    vote::HasViewNumber,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinError, JoinHandle},
};
use tracing::{error, info, warn};

use crate::{
    payloads::{Acked, Acks, Offer, PayloadQueue},
    store::{self, Anchor, ConsensusStore, Decided, ForeignWrite, Loaded, StateChange},
};

/// How many heights the decide log holds at most, unless configured otherwise.
///
/// An entry carries the certificates of its leaf. Once the stake table holds SLH-DSA keys, a
/// certificate carries one 17 KB signature per signer, about 1 MB with a hundred validators, so
/// an entry takes 1 to 2 MB and the log at most about 10 GB. The bound grows with the committee.
pub const DEFAULT_DECIDE_LOG_HEIGHTS: u64 = 5_000;

/// How many writes may wait for the batch being applied, unless configured otherwise.
///
/// Counted are batch operations, outputs and decides. None holds a payload. Apart from decides,
/// the largest is a certificate, which takes 1 to 2 MB once the stake table holds SLH-DSA keys.
/// A decide counts once however many leaves it has: its leaves are held by consensus already,
/// and only a store that falls behind makes writes pile up.
pub const DEFAULT_MAX_PENDING: usize = 1_000;

/// The writer cannot go on, so the node must stop.
#[derive(Debug, thiserror::Error)]
pub enum WriterError {
    /// The store failed. If it failed to apply a batch, whether the batch is on disk is known
    /// only once the store is reopened.
    #[error("consensus store failed: {0:#}")]
    Store(anyhow::Error),

    /// A write could not be encoded. Consensus would wait for it forever.
    #[error("failed to encode a storage write: {0:#}")]
    Encoding(anyhow::Error),

    /// More writes queued behind the batch being applied than the writer holds. The store fell
    /// behind, so the writer stops instead of growing without bound.
    #[error("consensus store fell behind: {0} writes queued")]
    Full(usize),

    /// The blocking task applying a batch was cancelled, as at runtime shutdown.
    #[error("storage task cancelled")]
    Cancelled,
}

/// What of a decided leaf's state its decide log entry carries.
pub trait DecidedState<T: NodeType>: Send + Sync {
    /// The parts of `entry`'s state, the state after `leaf`, that `leaf`'s header only commits
    /// to, or `None` if this node did not validate `leaf`.
    fn state(&self, leaf: &Leaf2<T>, entry: &StateEntry<T>) -> Option<StateChange>;
}

/// The writer of a [`ConsensusStore`], which consensus writes through.
///
/// It keeps what a node finds again after a restart: its proposals, locks, actions, the decided
/// chain since the store last acknowledged it, the payloads the stores acknowledged, and the
/// validators' service records. It stores no VID shares, so it suits the payload modes in which
/// votes wait for stored payloads only.
pub struct Writer<T: NodeType, S> {
    store: ConsensusStore<T, S>,

    /// Writes not yet handed to the store.
    pending: Pending<T>,

    /// The batch being applied, if any.
    applying: Option<JoinHandle<Applied<T>>>,

    /// The error [`ConsensusStorage::next`] reports next.
    fatal: Option<WriterError>,

    /// Set once a write failed. No batch is applied after it, as the store's state is unknown.
    stopped: bool,

    /// Outputs of applied batches, not yet returned by [`ConsensusStorage::next`].
    durable: VecDeque<StorageOutput<T>>,

    /// State certificates written since this writer started and not yet decided, by the view of
    /// their epoch root. A decide finds them here even before their write is durable.
    state_certs: BTreeMap<ViewNumber, LightClientStateUpdateCertificateV2<T>>,

    /// The latest of each value the store may only raise, as written or queued.
    marks: Marks,

    /// How many heights the decide log holds at most.
    decide_log_heights: u64,

    /// How many writes may wait for the batch being applied.
    max_pending: usize,

    /// Where payloads go to the stores.
    payloads: PayloadQueue,

    /// The stores' acknowledgements of the payloads offered on `payloads`.
    acks: Acks,

    /// Writes from elsewhere, for the next batch.
    foreign: mpsc::UnboundedReceiver<ForeignWrite>,

    /// What of the decided leaves' states their decide log entries carry, if anything.
    decided_state: Option<Arc<dyn DecidedState<T>>>,

    /// When each payload the queue holds was offered. Like the queue, it holds a payload until
    /// a store acknowledges it.
    offered: BTreeMap<Acked, Instant>,

    metrics: PayloadMetrics,
}

/// How long votes wait for stored payloads.
struct PayloadMetrics {
    /// From offering a payload until a store acknowledges it.
    acked: Box<dyn Histogram>,

    /// From offering a payload until its acknowledgement is durable, which a vote waits for.
    durable: Box<dyn Histogram>,
}

impl PayloadMetrics {
    fn new(metrics: &dyn Metrics) -> Self {
        let seconds = || Some("seconds".to_string());
        Self {
            acked: metrics.create_histogram("payload_ack_duration".into(), seconds()),
            durable: metrics.create_histogram("payload_durable_duration".into(), seconds()),
        }
    }
}

impl<T: NodeType, S: Store> Writer<T, S> {
    /// The writer of `store`, which holds `loaded`, offering payloads on `payloads`, whose
    /// acknowledgements come on `acks`. It never lowers the values that may only rise, starting
    /// from those in `loaded`, and from now on writes from elsewhere to `store` go through it.
    pub fn new(
        store: ConsensusStore<T, S>,
        loaded: &Loaded<T>,
        payloads: PayloadQueue,
        acks: Acks,
    ) -> Self {
        let (writer, foreign) = mpsc::unbounded_channel();
        store.attach_writer(writer);
        Self {
            store,
            pending: Pending::default(),
            applying: None,
            fatal: None,
            stopped: false,
            durable: VecDeque::new(),
            state_certs: BTreeMap::new(),
            marks: Marks::of(loaded),
            decide_log_heights: DEFAULT_DECIDE_LOG_HEIGHTS,
            max_pending: DEFAULT_MAX_PENDING,
            payloads,
            acks,
            foreign,
            decided_state: None,
            offered: BTreeMap::new(),
            metrics: PayloadMetrics::new(&NoMetrics),
        }
    }

    /// Records in `metrics` how long votes wait for stored payloads. Without it nothing is
    /// recorded.
    pub fn with_metrics(mut self, metrics: &dyn Metrics) -> Self {
        self.metrics = PayloadMetrics::new(metrics);
        self
    }

    /// Sets how many heights the decide log holds at most.
    ///
    /// Once it holds more, the writer drops its oldest entries, which the store then lacks and
    /// its API services fill from those of other validators. A store that acknowledges nothing
    /// for this long has stopped acknowledging payloads too, so this node has stopped voting
    /// already, and others decided the blocks, whose stores have them.
    pub fn with_decide_log_heights(mut self, heights: u64) -> Self {
        self.decide_log_heights = heights.max(1);
        self
    }

    /// Sets what of the decided leaves' states their decide log entries carry. Without it they
    /// carry none.
    pub fn with_decided_state(mut self, decided_state: Arc<dyn DecidedState<T>>) -> Self {
        self.decided_state = Some(decided_state);
        self
    }

    /// Sets how many writes may wait for the batch being applied before the writer stops.
    pub fn with_max_pending(mut self, writes: usize) -> Self {
        self.max_pending = writes;
        self
    }

    /// Starts applying the queued writes unless a batch is being applied.
    fn start(&mut self) {
        if self.stopped {
            // Nothing is written any more, so what is queued is dropped instead of kept.
            self.pending = Pending::default();
            return;
        }
        if self.applying.is_some() || self.pending.is_empty() {
            return;
        }
        let mut pending = mem::take(&mut self.pending);
        pending.latest_lock = self.marks.lock;
        if !pending.writes() {
            // Nothing to write, and everything queued before is durable.
            self.durable.extend(pending.outputs);
            for done in pending.foreign {
                let _ = done.send(Ok(()));
            }
            return;
        }
        let store = self.store.clone();
        let decided_state = self.decided_state.clone();
        let task = tokio::task::spawn_blocking(move || pending.apply(&store, decided_state));
        self.applying = Some(task);
    }

    /// Waits for the batch being applied, if any, and moves its outputs to `durable`.
    ///
    /// Cancel-safe: a batch in progress stays in progress.
    async fn finish(&mut self) -> Result<(), WriterError> {
        let Some(task) = self.applying.as_mut() else {
            return Ok(());
        };
        let joined = task.await;
        self.finished(joined)
    }

    /// Moves the outputs of the batch that was applied to `durable`, and reports its writes from
    /// elsewhere.
    fn finished(&mut self, joined: Result<Applied<T>, JoinError>) -> Result<(), WriterError> {
        self.applying = None;
        let applied = match joined {
            Ok(applied) => applied,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => {
                self.stop();
                return Err(WriterError::Cancelled);
            },
        };
        if let Err(err) = applied.result {
            self.stop();
            for done in applied.foreign {
                let _ = done.send(Err(anyhow::anyhow!("the consensus store failed: {err}")));
            }
            return Err(err);
        }
        self.durable.extend(applied.outputs);
        for done in applied.foreign {
            let _ = done.send(Ok(()));
        }
        if applied.decides {
            self.store.decide_log_written();
        }
        Ok(())
    }

    /// Stops writing for good: drops what is queued, and fails the writes from elsewhere that are
    /// queued or still to come, so that none of their callers waits for a write that never
    /// happens.
    fn stop(&mut self) {
        self.stopped = true;
        self.foreign.close();
        let refused = || Err(anyhow::anyhow!("the consensus store writer stopped"));
        for done in mem::take(&mut self.pending).foreign {
            let _ = done.send(refused());
        }
        while let Ok(write) = self.foreign.try_recv() {
            let _ = write.done.send(refused());
        }
    }

    /// Persists that a store acknowledged the payload `acked`, and reports it once durable.
    fn payload_acked(&mut self, (view, commitment): Acked) {
        if let Some(offered) = self.offered.get(&(view, commitment)) {
            self.metrics
                .acked
                .add_point(offered.elapsed().as_secs_f64());
        }
        let written = store::put_payload_ack(&mut self.pending.batch, view, &commitment);
        self.queued(written, StorageOutput::Payload(view, commitment));
    }

    /// Adds a write from elsewhere to the next batch.
    fn take_foreign(&mut self, write: ForeignWrite) {
        self.pending.batch.append(write.batch);
        self.pending.foreign.push(write.done);
    }

    /// Stops the writer, since consensus would wait forever for a write that cannot be encoded.
    fn fail(&mut self, err: anyhow::Error) {
        error!(err = format!("{err:#}"), "failed to encode a storage write");
        self.stop();
        self.fatal.get_or_insert(WriterError::Encoding(err));
    }

    /// Reports `output` once the batch holding the write is durable, unless the write failed.
    fn queued(&mut self, written: anyhow::Result<()>, output: StorageOutput<T>) {
        match written {
            Ok(()) => self.pending.outputs.push(output),
            Err(err) => self.fail(err.context(format!("{output:?}"))),
        }
    }

    /// Moves the anchor to the newest of `leaves`, which hold no payloads, unless a decide that
    /// fills a gap leaves it behind the anchor, and drops the decide log entries the log no
    /// longer holds.
    fn advance_anchor(
        &mut self,
        leaves: &[Leaf2<T>],
        cert1: &Certificate1<T>,
        cert2: Option<&Certificate2<T>>,
    ) {
        let Some(newest) = leaves.first() else {
            return;
        };
        let height = newest.height();
        if self.marks.anchor >= Some(height) {
            return;
        }
        let anchor = Anchor {
            leaf: newest.clone(),
            cert1: cert1.clone(),
            cert2: cert2.cloned(),
        };
        match store::put_anchor(&mut self.pending.batch, &anchor) {
            Ok(()) => self.marks.anchor = Some(height),
            Err(err) => self.fail(err.context(format!("anchor at height {height}"))),
        }
        self.pending.trim_before = (height + 1).checked_sub(self.decide_log_heights);
    }
}

impl<T: NodeType, S: Store> ConsensusStorage<T> for Writer<T, S> {
    type Error = WriterError;

    fn append_proposal(&mut self, proposal: SignedProposal<T, Proposal<T>>) {
        let view = proposal.data.view_number;
        let commitment = proposal_commitment(&proposal.data);
        let written = store::put_proposal(&mut self.pending.batch, &proposal);
        self.queued(written, StorageOutput::Proposal(view, commitment));
    }

    fn append_vid(&mut self, _vid_share: VidDisperseShare2<T>) {
        // Votes wait for stored payloads instead.
    }

    /// Offers the payload to the stores. [`StorageOutput::Payload`] reports one of them durable.
    fn append_da(
        &mut self,
        view: ViewNumber,
        _epoch: EpochNumber,
        block_payload: T::BlockPayload,
        metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
        vid_commit: VidCommitment,
    ) {
        let VidCommitment::V2(commitment) = vid_commit else {
            warn!(%view, "payload with a VID commitment before V2; not offered to the stores");
            return;
        };
        self.offered
            .entry((view, commitment))
            .or_insert_with(Instant::now);
        self.payloads.offer(Offer {
            view,
            commitment,
            ns_table: Bytes::from_owner(metadata.encode()),
            // Shares the payload's buffer rather than copying it.
            payload: Bytes::from_owner(block_payload.encode()),
        });
    }

    fn append_boundary_qc2(&mut self, qc: Certificate1<T>) {
        let lock = LockView::of(&qc);
        if self.marks.boundary >= Some(lock) {
            return;
        }
        match store::put_boundary_qc(&mut self.pending.batch, &qc) {
            Ok(()) => self.marks.boundary = Some(lock),
            Err(err) => self.fail(err.context(format!("boundary qc of view {}", qc.view_number()))),
        }
    }

    /// Every lock is stored, an earlier one than a stored lock too: a restarted node can give up
    /// a lock whose payload no store acknowledged, and then locks earlier ones again.
    fn append_high_qc2(&mut self, high_qc: Certificate1<T>) {
        let lock = LockView::of(&high_qc);
        self.marks.lock = self.marks.lock.max(Some(lock));
        let written = store::put_lock(&mut self.pending.batch, &high_qc);
        self.queued(written, StorageOutput::HighQc(lock));
    }

    fn append_state_cert(
        &mut self,
        view: ViewNumber,
        state_cert: LightClientStateUpdateCertificateV2<T>,
    ) {
        match store::put_pending_state_cert(&mut self.pending.batch, view, &state_cert) {
            Ok(()) => {
                self.state_certs.insert(view, state_cert);
            },
            Err(err) => self.fail(err.context(format!("state certificate of view {view}"))),
        }
    }

    fn update_decided_upgrade_certificate(&mut self, cert: UpgradeCertificate<T>) {
        if let Err(err) = store::put_upgrade_cert(&mut self.pending.batch, &cert) {
            self.fail(err.context("upgrade certificate"));
        }
    }

    /// Proposals, votes and timeout votes raise the acted view; votes also raise the restart
    /// view past `view`.
    fn record_action(&mut self, view: ViewNumber, kind: ActionKind) {
        let mut written = Ok(());
        if self.marks.acted < Some(view) {
            written = store::put_acted_view(&mut self.pending.batch, view);
            self.marks.acted = Some(view);
        }
        if kind == ActionKind::Vote && self.marks.restart < Some(view + 1) {
            written = written.and(store::put_restart_view(&mut self.pending.batch, view + 1));
            self.marks.restart = Some(view + 1);
        }
        self.queued(written, StorageOutput::Action(view, kind));
    }

    /// Appends the decide to the decide log, moves the anchor forward to its newest leaf, and
    /// marks the state certificates of its leaves as decided.
    fn append_decided(
        &mut self,
        leaves: &[Leaf2<T>],
        cert1: &Certificate1<T>,
        cert2: Option<&Certificate2<T>>,
        vid_shares: &[Option<VidDisperseShare2<T>>],
        states: &[Option<&StateEntry<T>>],
    ) {
        // Only the certificates of these leaves: a later decide may fill a gap before them.
        let state_certs = leaves
            .iter()
            .filter_map(|leaf| {
                let view = leaf.view_number();
                self.state_certs.remove(&view).map(|cert| (view, cert))
            })
            .collect();
        // A queued decide holds no payloads, which may be large and are stored apart.
        let leaves: Vec<_> = leaves
            .iter()
            .map(|leaf| {
                let mut leaf = leaf.clone();
                leaf.unfill_block_payload();
                leaf
            })
            .collect();
        self.advance_anchor(&leaves, cert1, cert2);
        // The entries are built where the batch is applied, off the coordinator.
        self.pending.decided.push(Decide {
            leaves,
            cert1: cert1.clone(),
            cert2: cert2.cloned(),
            vid_common: vid_shares
                .iter()
                .map(|share| share.as_ref().map(|share| share.common.clone()))
                .collect(),
            state_certs,
            // Cheap to clone, and kept only if the entries carry states.
            states: match self.decided_state {
                Some(_) => states
                    .iter()
                    .map(|state| {
                        let mut state = state.cloned()?;
                        state.leaf.unfill_block_payload();
                        Some(state)
                    })
                    .collect(),
                None => Vec::new(),
            },
        });
    }

    fn append_service_record(&mut self, record: &SignedServiceRecord<T>) {
        if let Err(err) = store::put_service_record(&mut self.pending.batch, record) {
            self.fail(err.context(format!("service record of {}", record.signer)));
        }
    }

    fn drop_service_records(&mut self, epoch: EpochNumber) {
        let drop = &mut self.pending.drop_service_records_before;
        *drop = (*drop).max(Some(epoch));
    }

    /// Starts applying the queued writes whenever no batch is being applied. Cancel-safe: a
    /// batch in progress stays in progress.
    async fn next(&mut self) -> Result<StorageOutput<T>, WriterError> {
        loop {
            if let Some(err) = self.fatal.take() {
                return Err(err);
            }
            if let Some(output) = self.durable.pop_front() {
                if let StorageOutput::Payload(view, commitment) = &output
                    && let Some(offered) = self.offered.remove(&(*view, *commitment))
                {
                    self.metrics
                        .durable
                        .add_point(offered.elapsed().as_secs_f64());
                }
                return Ok(output);
            }
            self.start();
            // What is left queued waits for the batch being applied. Checked on every poll,
            // which the coordinator makes after each of its steps.
            let queued = self.pending.len();
            if !self.stopped && queued > self.max_pending {
                self.stop();
                error!(queued, "consensus store fell behind");
                return Err(WriterError::Full(queued));
            }
            if !self.durable.is_empty() {
                continue;
            }
            let (applying, acks, foreign) = (&mut self.applying, &mut self.acks, &mut self.foreign);
            let joined = async {
                match applying {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                joined = joined => self.finished(joined)?,
                Some(acked) = acks.recv() => self.payload_acked(acked),
                Some(write) = foreign.recv() => self.take_foreign(write),
            }
        }
    }

    /// Whether the payload queue holds as many payloads as it may. An acknowledgement makes room,
    /// and is reported as [`StorageOutput::Payload`].
    fn is_full(&self) -> bool {
        self.payloads.is_full()
    }

    /// Deletes the stored proposals, locks and undecided state certificates of views before
    /// `view`, but keeps the latest lock, which a restarted node resumes with.
    ///
    /// Writes already queued still complete.
    fn gc(&mut self, view: ViewNumber) {
        self.state_certs = self.state_certs.split_off(&view);
        let gc = &mut self.pending.gc_before;
        *gc = (*gc).max(Some(view));
    }

    async fn flush(mut self) {
        if self.stopped {
            error!("storage failed before shutdown; nothing more is written");
            return;
        }
        info!("flushing storage during shutdown");
        loop {
            self.start();
            if self.applying.is_none() {
                break;
            }
            if let Err(err) = self.finish().await {
                error!(%err, "storage failed during shutdown");
                return;
            }
        }
        info!("storage flush complete");
    }
}

/// The latest of each value the store may only raise: the boundary certificate, the acted and
/// restart views, and the height of the anchor. The writer compares against them before it
/// queues a write, so that a value is never lowered. Also the latest lock, which garbage
/// collection keeps.
#[derive(Clone, Copy, Debug, Default)]
struct Marks {
    boundary: Option<LockView>,
    lock: Option<LockView>,
    acted: Option<ViewNumber>,
    restart: Option<ViewNumber>,
    anchor: Option<u64>,
}

impl Marks {
    /// The values a restarted node finds in its store.
    fn of<T: NodeType>(loaded: &Loaded<T>) -> Self {
        Self {
            boundary: loaded.boundary_qc.as_ref().map(LockView::of),
            lock: loaded.locked_qc.as_ref().map(LockView::of),
            acted: loaded.acted_view,
            restart: loaded.restart_view,
            anchor: loaded.anchor.as_ref().map(|anchor| anchor.leaf.height()),
        }
    }
}

/// A batch and what to report once it is durable.
struct Pending<T: NodeType> {
    batch: Batch,
    outputs: Vec<StorageOutput<T>>,

    /// Decides whose decide log entries are added to `batch` where it is applied, after the rest
    /// of it.
    decided: Vec<Decide<T>>,

    /// The height before which the decide log holds no entries once the batch is applied.
    trim_before: Option<u64>,

    /// The latest view garbage collection was asked for. Only the latest counts, so it is
    /// added to `batch` once, where it is applied.
    gc_before: Option<ViewNumber>,

    /// The latest lock when the batch starts, which garbage collection keeps.
    latest_lock: Option<LockView>,

    /// The latest epoch before which service records are dropped, added like `gc_before`.
    drop_service_records_before: Option<EpochNumber>,

    /// The writes from elsewhere in `batch`, to report once it is durable.
    foreign: Vec<oneshot::Sender<anyhow::Result<()>>>,
}

impl<T: NodeType> Default for Pending<T> {
    fn default() -> Self {
        Self {
            batch: Batch::new(),
            outputs: Vec::new(),
            decided: Vec::new(),
            trim_before: None,
            gc_before: None,
            latest_lock: None,
            foreign: Vec::new(),
            drop_service_records_before: None,
        }
    }
}

impl<T: NodeType> Pending<T> {
    fn is_empty(&self) -> bool {
        self.outputs.is_empty() && self.foreign.is_empty() && !self.writes()
    }

    /// Whether the batch changes the store.
    fn writes(&self) -> bool {
        !self.batch.is_empty()
            || !self.decided.is_empty()
            || self.gc_before.is_some()
            || self.drop_service_records_before.is_some()
    }

    /// The batch operations, outputs and decides queued.
    fn len(&self) -> usize {
        self.batch.ops().len() + self.outputs.len() + self.decided.len()
    }

    /// Adds the decide log entries, garbage collection and trimming to the batch and applies
    /// it. Blocks on the store.
    fn apply<S: Store>(
        mut self,
        store: &ConsensusStore<T, S>,
        decided_state: Option<Arc<dyn DecidedState<T>>>,
    ) -> Applied<T> {
        let decides = !self.decided.is_empty();
        let result = self
            .complete(store, decided_state.as_deref())
            .and_then(|()| {
                store
                    .store()
                    .apply(&self.batch)
                    .map_err(|err| WriterError::Store(err.into()))
            });
        Applied {
            outputs: self.outputs,
            foreign: self.foreign,
            decides,
            result,
        }
    }

    /// Adds the decide log entries of `decided` and the garbage collection, and drops the
    /// entries the log no longer holds.
    fn complete<S: Store>(
        &mut self,
        store: &ConsensusStore<T, S>,
        decided_state: Option<&dyn DecidedState<T>>,
    ) -> Result<(), WriterError> {
        // No other batch is applied meanwhile, so this is what the batch applies on top of.
        let snap = store
            .store()
            .snapshot()
            .map_err(|err| WriterError::Store(err.into()))?;
        for decide in mem::take(&mut self.decided) {
            decide.add_to(&mut self.batch, &snap, decided_state)?;
        }
        if let Some(view) = self.gc_before {
            store::collect_garbage(&mut self.batch, view, self.latest_lock);
        }
        if let Some(epoch) = self.drop_service_records_before {
            store::drop_service_records(&mut self.batch, epoch);
        }
        let Some(before) = self.trim_before else {
            return Ok(());
        };
        if let Some(earliest) = store.earliest_decided().map_err(WriterError::Store)?
            && earliest < before
        {
            warn!(
                from = earliest,
                to = before,
                "the decide log is full; dropping its oldest entries, which the store's API \
                 services fill from those of other validators"
            );
        }
        // Also drops entries of this batch, which the store does not show yet.
        store::drop_decided_before(&mut self.batch, before);
        Ok(())
    }
}

struct Applied<T: NodeType> {
    outputs: Vec<StorageOutput<T>>,
    foreign: Vec<oneshot::Sender<anyhow::Result<()>>>,

    /// Whether the batch added decide log entries.
    decides: bool,

    result: Result<(), WriterError>,
}

/// A decide, as [`ConsensusStorage::append_decided`] takes it, for its decide log entries.
struct Decide<T: NodeType> {
    /// Newest first, without payloads.
    leaves: Vec<Leaf2<T>>,
    cert1: Certificate1<T>,
    cert2: Option<Certificate2<T>>,
    vid_common: Vec<Option<AvidmGf2Common>>,

    /// The state certificates of the decide's leaves that the writer has written since it
    /// started.
    state_certs: BTreeMap<ViewNumber, LightClientStateUpdateCertificateV2<T>>,

    /// The state of each leaf, where this node has it; empty if the entries carry no states.
    states: Vec<Option<StateEntry<T>>>,
}

impl<T: NodeType> Decide<T> {
    /// Adds the entries of the decide to `batch`, and stores the state certificates of its leaves
    /// as decided. `snap` holds what the store held before `batch`. Each entry carries what
    /// `decided_state` makes of its leaf's state.
    fn add_to(
        &self,
        batch: &mut Batch,
        snap: &impl consensus_store::Snapshot,
        decided_state: Option<&dyn DecidedState<T>>,
    ) -> Result<(), WriterError> {
        let decided = self.cert1.view_number();
        let context = |err: anyhow::Error| err.context(format!("leaves decided in view {decided}"));
        let mut newest_cert_epoch = None;
        for (i, leaf) in self.leaves.iter().enumerate() {
            let view = leaf.view_number();
            let state_cert = match self.state_certs.get(&view) {
                Some(cert) => Some(cert.clone()),
                None => store::pending_state_cert(snap, view)
                    .map_err(|err| WriterError::Store(context(err)))?,
            };
            if let Some(cert) = &state_cert {
                store::decide_state_cert(batch, view, cert)
                    .map_err(|err| WriterError::Encoding(context(err)))?;
                newest_cert_epoch = newest_cert_epoch.max(Some(cert.epoch));
            }
            // Leaves are newest first: the one before in the slice is the child.
            let cert1 = match i {
                0 => self.cert1.clone(),
                _ => self.leaves[i - 1].justify_qc().clone(),
            };
            let entry = Decided {
                cert1,
                cert2: self.cert2.clone().filter(|_| i == 0),
                vid_common: self.vid_common.get(i).cloned().flatten(),
                state_cert,
                state: decided_state
                    .zip(self.states.get(i).and_then(Option::as_ref))
                    .and_then(|(decided_state, entry)| decided_state.state(leaf, entry)),
                leaf: leaf.clone(),
            };
            store::put_decided(batch, &entry).map_err(|err| WriterError::Encoding(context(err)))?;
        }
        if let Some(epoch) = newest_cert_epoch {
            store::forget_state_certs_before(batch, epoch);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
