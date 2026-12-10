//! The single writer of the consensus store.
//!
//! Writes are queued synchronously into a batch. While one batch is applied on a blocking
//! thread, the next one fills, so that all writes made during one commit share the next commit
//! and its fsync. Each write consensus waits on names the [`StorageOutput`] that reports it
//! durable.

use std::{
    collections::{BTreeMap, VecDeque},
    mem,
};

use consensus_api::discovery::SignedServiceRecord;
use consensus_store::{Batch, Store};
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
    traits::{BlockPayload, node_implementation::NodeType},
    vid::avidm_gf2::AvidmGf2Common,
    vote::HasViewNumber,
};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::store::{self, Anchor, ConsensusStore, Decided, Loaded};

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

/// The writer of a [`ConsensusStore`], which consensus writes through.
///
/// It keeps what a node finds again after a restart: its proposals, locks, actions, the decided
/// chain since the store last acknowledged it, and the validators' service records. It stores no
/// VID shares, so it suits the payload modes in which votes wait for stored payloads only.
pub struct Writer<T: NodeType, S> {
    store: ConsensusStore<T, S>,

    /// Writes not yet handed to the store.
    pending: Pending<T>,

    /// The batch being applied, if any, with when it must be done.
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
}

impl<T: NodeType, S: Store> Writer<T, S> {
    /// The writer of `store`, which holds `loaded`. It never lowers the values that may only
    /// rise, starting from those in `loaded`.
    pub fn new(store: ConsensusStore<T, S>, loaded: &Loaded<T>) -> Self {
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
        }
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
            return;
        }
        let store = self.store.clone();
        let task = tokio::task::spawn_blocking(move || pending.apply(&store));
        self.applying = Some(task);
    }

    /// Waits for the batch being applied, if any, and moves its outputs to `durable`.
    ///
    /// Cancel-safe: a batch in progress stays in progress.
    async fn finish(&mut self) -> Result<(), WriterError> {
        let Some(task) = self.applying.as_mut() else {
            return Ok(());
        };
        let applied = match task.await {
            Ok(applied) => applied,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => {
                self.applying = None;
                self.stopped = true;
                return Err(WriterError::Cancelled);
            },
        };
        self.applying = None;
        if let Err(err) = applied.result {
            self.stopped = true;
            return Err(err);
        }
        self.durable.extend(applied.outputs);
        Ok(())
    }

    /// Stops the writer, since consensus would wait forever for a write that cannot be encoded.
    fn fail(&mut self, err: anyhow::Error) {
        error!(err = format!("{err:#}"), "failed to encode a storage write");
        self.stopped = true;
        self.fatal.get_or_insert(WriterError::Encoding(err));
    }

    /// Reports `output` once the batch holding the write is durable, unless the write failed.
    fn queued(&mut self, written: anyhow::Result<()>, output: StorageOutput<T>) {
        match written {
            Ok(()) => self.pending.outputs.push(output),
            Err(err) => self.fail(err.context(format!("{output:?}"))),
        }
    }

    /// Moves the anchor to the newest of `leaves`, which hold no payloads, unless a decide that fills a gap leaves it
    /// behind the anchor, and drops the decide log entries the log no longer holds.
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

    fn append_da(
        &mut self,
        _view_number: ViewNumber,
        _epoch: EpochNumber,
        _block_payload: T::BlockPayload,
        _metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
        _vid_commit: VidCommitment,
    ) {
        // Payloads are kept apart from the consensus store.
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
        _states: &[Option<&StateEntry<T>>],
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
                return Ok(output);
            }
            self.start();
            // What is left queued waits for the batch being applied. Checked on every poll,
            // which the coordinator makes after each of its steps.
            let queued = self.pending.len();
            if !self.stopped && queued > self.max_pending {
                self.stopped = true;
                error!(queued, "consensus store fell behind");
                return Err(WriterError::Full(queued));
            }
            if !self.durable.is_empty() {
                continue;
            }
            if self.applying.is_none() {
                // Only a new write, which needs `&mut self`, can bring more.
                return std::future::pending().await;
            }
            self.finish().await?;
        }
    }

    /// The writer keeps no payloads.
    fn is_full(&self) -> bool {
        false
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
            drop_service_records_before: None,
        }
    }
}

impl<T: NodeType> Pending<T> {
    fn is_empty(&self) -> bool {
        self.outputs.is_empty() && !self.writes()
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
    fn apply<S: Store>(mut self, store: &ConsensusStore<T, S>) -> Applied<T> {
        let result = self.complete(store).and_then(|()| {
            store
                .store()
                .apply(&self.batch)
                .map_err(|err| WriterError::Store(err.into()))
        });
        Applied {
            outputs: self.outputs,
            result,
        }
    }

    /// Adds the decide log entries of `decided` and the garbage collection, and drops the
    /// entries the log no longer holds.
    fn complete<S: Store>(&mut self, store: &ConsensusStore<T, S>) -> Result<(), WriterError> {
        // No other batch is applied meanwhile, so this is what the batch applies on top of.
        let snap = store
            .store()
            .snapshot()
            .map_err(|err| WriterError::Store(err.into()))?;
        for decide in mem::take(&mut self.decided) {
            decide.add_to(&mut self.batch, &snap)?;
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
}

impl<T: NodeType> Decide<T> {
    /// Adds the entries of the decide to `batch`, and stores the state certificates of its leaves
    /// as decided. `snap` holds what the store held before `batch`.
    fn add_to(
        &self,
        batch: &mut Batch,
        snap: &impl consensus_store::Snapshot,
    ) -> Result<(), WriterError> {
        let decided = self.cert1.view_number();
        let context = |err: anyhow::Error| err.context(format!("leaves decided in view {decided}"));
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
                leaf: leaf.clone(),
            };
            store::put_decided(batch, &entry).map_err(|err| WriterError::Encoding(context(err)))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
