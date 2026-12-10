use std::{
    collections::BTreeMap, convert::Infallible, marker::PhantomData, sync::Arc, time::Duration,
};

use async_trait::async_trait;
use committable::Commitment;
use consensus_api::discovery::SignedServiceRecord;
#[cfg(any(test, feature = "testing"))]
use hotshot_example_types::storage_types::TestStorage;
use hotshot_metrics::{Histogram, Metrics};
use hotshot_types::{
    data::{
        DaProposal2, EpochNumber, Leaf2, QuorumProposalWrapper, VidCommitment, VidCommitment2,
        VidDisperseShare, VidDisperseShare2, ViewNumber,
    },
    event::HotShotAction,
    message::Proposal as SignedProposal,
    signer::Signer,
    simple_certificate::{LightClientStateUpdateCertificateV2, UpgradeCertificate},
    simple_vote::LockView,
    traits::{
        BlockPayload, EncodeBytes, node_implementation::NodeType, storage::Storage as StorageTrait,
    },
    utils::EpochTransitionIndicator,
    vote::HasViewNumber,
};
use tokio::{
    task::{AbortHandle, JoinSet},
    time::sleep,
};
use tracing::{error, info, warn};

use crate::{
    coordinator::metrics::{Measurement, finish_measurement},
    helpers::proposal_commitment,
    message::{Certificate1, Certificate2, Proposal},
    state::StateEntry,
};

const RETRY_DELAY: Duration = Duration::from_millis(300);

/// New protocol storage extension for data that is not part of the legacy HotShot storage trait.
#[async_trait]
pub trait NewProtocolStorage<T: NodeType>: StorageTrait<T> {
    /// Persist the locked QC, written before each phase-2 vote so the lock
    /// survives a restart instead of regressing to the decided-anchor QC.
    async fn append_high_qc2(&self, high_qc: Certificate1<T>) -> anyhow::Result<()>;

    /// Load the persisted locked QC, if any.
    async fn load_high_qc2(&self) -> anyhow::Result<Option<Certificate1<T>>>;

    /// Persist the own `Certificate1` of the last block of an epoch, at the
    /// block's own view.
    ///
    /// A re-vote request and the next epoch's first block name it, and
    /// nothing else carries it once the view has passed: without it a
    /// restarted node cannot lead either. Implementations keep the latest,
    /// ordered by epoch, then view, as a monotonic compare-and-set.
    async fn append_boundary_qc2(&self, qc: Certificate1<T>) -> anyhow::Result<()>;

    /// Load the persisted boundary certificate, if any.
    async fn load_boundary_qc2(&self) -> anyhow::Result<Option<Certificate1<T>>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionKind {
    Vote,
    Propose,
    /// A timeout vote that carries the signer's lock. Recorded before it is
    /// sent, so that a restarted node does not vote2 at a view it timed out.
    Timeout,
}

impl From<ActionKind> for HotShotAction {
    fn from(kind: ActionKind) -> Self {
        match kind {
            ActionKind::Vote => HotShotAction::Vote,
            ActionKind::Propose => HotShotAction::Propose,
            ActionKind::Timeout => HotShotAction::TimeoutVote,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageOutput<T: NodeType> {
    Proposal(ViewNumber, Commitment<Leaf2<T>>),
    Vid(ViewNumber),
    /// A store holds the payload of the block proposed in the view, with this commitment.
    Payload(ViewNumber, VidCommitment2),
    Action(ViewNumber, ActionKind),
    /// The locked QC at the given lock position has been durably persisted.
    HighQc(LockView),
}

impl<T: NodeType> StorageOutput<T> {
    pub fn view_number(&self) -> ViewNumber {
        match self {
            Self::Proposal(view, _)
            | Self::Vid(view)
            | Self::Payload(view, _)
            | Self::Action(view, _) => *view,
            Self::HighQc(lock) => lock.view,
        }
    }
}

/// Where consensus writes what it must find again after a restart.
///
/// Writes return at once and complete in the background. Those that consensus waits on report
/// their completion through [`ConsensusStorage::next`].
pub trait ConsensusStorage<T: NodeType>: Send {
    /// A failure after which the storage cannot go on, so the node must stop.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Stores a proposal with its leader's signature; reports [`StorageOutput::Proposal`].
    ///
    /// `proposal` must already be validated: `state_cert`'s presence is not re-checked here,
    /// only gated at write time by `state_cert_matches_parent` (received proposals) and
    /// `maybe_propose` (self-proposed ones). `seed_signed_proposals` reads persisted rows back
    /// on restart without re-checking, so that write-time gate is the only thing enforcing this.
    ///
    /// After a restart this node answers fetches from the stored copy, and the fetching peer
    /// checks the signature.
    fn append_proposal(&mut self, proposal: SignedProposal<T, Proposal<T>>);

    /// Stores this node's VID share; reports [`StorageOutput::Vid`].
    fn append_vid(&mut self, vid_share: VidDisperseShare2<T>);

    /// Stores a payload this node has.
    fn append_da(
        &mut self,
        view_number: ViewNumber,
        epoch: EpochNumber,
        block_payload: T::BlockPayload,
        metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
        vid_commit: VidCommitment,
    );

    /// Stores the own certificate of the last block of an epoch (see
    /// [`NewProtocolStorage::append_boundary_qc2`]). Nothing waits on it.
    fn append_boundary_qc2(&mut self, qc: Certificate1<T>);

    /// Stores the locked QC; reports [`StorageOutput::HighQc`], which gates the matching
    /// phase-2 vote.
    fn append_high_qc2(&mut self, high_qc: Certificate1<T>);

    /// Stores the state certificate of the epoch root decided in `view`.
    fn append_state_cert(
        &mut self,
        view: ViewNumber,
        state_cert: LightClientStateUpdateCertificateV2<T>,
    );

    /// Stores a decided upgrade certificate, which must survive until it takes effect.
    fn update_decided_upgrade_certificate(&mut self, cert: UpgradeCertificate<T>);

    /// Records that this node acted in `view`; reports [`StorageOutput::Action`].
    fn record_action(&mut self, view: ViewNumber, kind: ActionKind);

    /// Records a decide: `leaves` newest first, the certificates that decided the newest, and
    /// this node's VID share and the state of each leaf, where it has them.
    ///
    /// Called before the states of the decided leaves are dropped.
    fn append_decided(
        &mut self,
        leaves: &[Leaf2<T>],
        cert1: &Certificate1<T>,
        cert2: Option<&Certificate2<T>>,
        vid_shares: &[Option<VidDisperseShare2<T>>],
        states: &[Option<&StateEntry<T>>],
    );

    /// Stores a validator's record of its API service, which replaces the one stored for the
    /// validator in the record's epoch. Nothing waits on it.
    fn append_service_record(&mut self, record: &SignedServiceRecord<T>);

    /// Drops the service records of the epochs before `epoch`.
    fn drop_service_records(&mut self, epoch: EpochNumber);

    /// The next completed write that consensus waits on; pending while there is none.
    fn next(&mut self) -> impl Future<Output = Result<StorageOutput<T>, Self::Error>> + Send;

    /// Whether the storage takes no more payloads for now.
    fn is_full(&self) -> bool;

    /// Gives up the writes for views before `view` that have not completed.
    fn gc(&mut self, view: ViewNumber);

    /// Waits for all current writes to complete.
    fn flush(self) -> impl Future<Output = ()> + Send;
}

/// Request-to-completion latency of each storage operation, including task
/// queueing, backend lock waits, and error-retry loops. These latencies gate
/// consensus progress: proposal release waits on `append_proposal` and
/// `record_action(Propose)`, and phase-2 votes wait on `append_vid`,
/// `record_action(Vote)`, and `append_high_qc2`.
///
/// [`Measurement`] records on drop, so an op aborted by GC or shutdown still
/// records its elapsed time up to the abort.
pub struct StorageMetrics {
    append_vid: Arc<dyn Histogram>,
    append_da: Arc<dyn Histogram>,
    append_high_qc: Arc<dyn Histogram>,
    append_state_cert: Arc<dyn Histogram>,
    append_proposal: Arc<dyn Histogram>,
    record_action: Arc<dyn Histogram>,
}

impl StorageMetrics {
    pub fn new(m: &dyn Metrics) -> Self {
        let histogram = |name: &str| -> Arc<dyn Histogram> {
            m.create_histogram(format!("storage_{name}"), Some("s".into()))
                .into()
        };
        Self {
            append_vid: histogram("append_vid"),
            append_da: histogram("append_da"),
            append_high_qc: histogram("append_high_qc"),
            append_state_cert: histogram("append_state_cert"),
            append_proposal: histogram("append_proposal"),
            record_action: histogram("record_action"),
        }
    }
}

pub struct Storage<T: NodeType, S> {
    storage: S,
    signer: Signer<T>,
    tasks: JoinSet<Option<StorageOutput<T>>>,
    handles: BTreeMap<ViewNumber, Vec<AbortHandle>>,
    metrics: Option<StorageMetrics>,

    /// Whether a test made the storage full.
    #[cfg(test)]
    full: bool,
}

impl<T: NodeType, S: NewProtocolStorage<T>> Storage<T, S> {
    pub fn new(storage: S, signer: Signer<T>) -> Self {
        Self {
            storage,
            signer,
            tasks: JoinSet::new(),
            handles: BTreeMap::new(),
            metrics: None,
            #[cfg(test)]
            full: false,
        }
    }

    /// Makes the storage report itself full, or not.
    #[cfg(test)]
    pub(crate) fn set_full(&mut self, full: bool) {
        self.full = full;
    }

    pub fn with_metrics(mut self, m: &dyn Metrics) -> Self {
        if m.is_recording() {
            self.metrics = Some(StorageMetrics::new(m));
        }
        self
    }
}

impl<T: NodeType, S: NewProtocolStorage<T>> ConsensusStorage<T> for Storage<T, S> {
    type Error = Infallible;

    fn append_vid(&mut self, vid_share: VidDisperseShare2<T>) {
        let view = vid_share.view_number;
        let storage = self.storage.clone();
        let signer = self.signer.clone();
        let timer = self
            .metrics
            .as_ref()
            .map(|m| Measurement::start(m.append_vid.clone()));
        let handle = self.tasks.spawn(async move {
            let Ok(signature) = signer.sign(vid_share.epoch, vid_share.payload_commitment.as_ref())
            else {
                error!("failed to sign VID share for storage");
                return None;
            };
            let proposal = SignedProposal::new(VidDisperseShare::V2(vid_share), signature);
            loop {
                match storage.append_vid(&proposal).await {
                    Ok(()) => {
                        finish_measurement(timer);
                        return Some(StorageOutput::Vid(view));
                    },
                    Err(err) => {
                        warn!(%err, "failed to append VID share, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view).or_default().push(handle);
    }

    fn append_da(
        &mut self,
        view_number: ViewNumber,
        epoch: EpochNumber,
        block_payload: T::BlockPayload,
        metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
        vid_commit: VidCommitment,
    ) {
        let storage = self.storage.clone();
        let signer = self.signer.clone();
        let timer = self
            .metrics
            .as_ref()
            .map(|m| Measurement::start(m.append_da.clone()));
        let handle = self.tasks.spawn(async move {
            let data = DaProposal2 {
                encoded_transactions: block_payload.encode(),
                metadata,
                view_number,
                epoch: Some(epoch),
                epoch_transition_indicator: EpochTransitionIndicator::NotInTransition,
            };
            let Ok(signature) = signer.sign(Some(epoch), &[]) else {
                error!("failed to sign DA proposal for storage");
                return None;
            };
            let proposal = SignedProposal::new(data, signature);
            loop {
                match storage.append_da2(&proposal, vid_commit).await {
                    Ok(()) => {
                        finish_measurement(timer);
                        return None;
                    },
                    Err(err) => {
                        warn!(%err, "failed to append DA proposal, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view_number).or_default().push(handle);
    }

    fn append_boundary_qc2(&mut self, qc: Certificate1<T>) {
        let view = qc.view_number();
        let storage = self.storage.clone();
        // Not registered with the decided-view GC, which would abort a write
        // still retrying once a decide passes the block: nothing else carries
        // the certificate by then. A late write is harmless, since only a later
        // certificate replaces the stored one.
        self.tasks.spawn(async move {
            loop {
                match storage.append_boundary_qc2(qc.clone()).await {
                    Ok(()) => return None,
                    Err(err) => {
                        warn!(%err, %view, "failed to append boundary qc, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
    }

    fn append_high_qc2(&mut self, high_qc: Certificate1<T>) {
        let view = high_qc.view_number();
        let lock = LockView::of(&high_qc);
        let storage = self.storage.clone();
        let timer = self
            .metrics
            .as_ref()
            .map(|m| Measurement::start(m.append_high_qc.clone()));
        let handle = self.tasks.spawn(async move {
            loop {
                match storage.append_high_qc2(high_qc.clone()).await {
                    Ok(()) => {
                        finish_measurement(timer);
                        return Some(StorageOutput::HighQc(lock));
                    },
                    Err(err) => {
                        warn!(%err, %view, "failed to append high qc, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view).or_default().push(handle);
    }

    fn append_state_cert(
        &mut self,
        view: ViewNumber,
        state_cert: LightClientStateUpdateCertificateV2<T>,
    ) {
        let storage = self.storage.clone();
        let timer = self
            .metrics
            .as_ref()
            .map(|m| Measurement::start(m.append_state_cert.clone()));
        let handle = self.tasks.spawn(async move {
            loop {
                match storage.update_state_cert(state_cert.clone()).await {
                    Ok(()) => {
                        finish_measurement(timer);
                        return None;
                    },
                    Err(err) => {
                        warn!(%err, epoch = %state_cert.epoch, "failed to append state cert, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view).or_default().push(handle);
    }

    fn update_decided_upgrade_certificate(&mut self, cert: UpgradeCertificate<T>) {
        // Keyed at `new_version_first_view` so the decided-view GC cannot abort the write
        // before the certificate takes effect.
        let view = cert.data.new_version_first_view;
        let storage = self.storage.clone();
        let handle = self.tasks.spawn(async move {
            loop {
                match storage
                    .update_decided_upgrade_certificate(Some(cert.clone()))
                    .await
                {
                    Ok(()) => return None,
                    Err(err) => {
                        warn!(%err, "failed to persist decided upgrade certificate, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view).or_default().push(handle);
    }

    fn append_proposal(&mut self, proposal: SignedProposal<T, Proposal<T>>) {
        let view = proposal.data.view_number;
        let commitment = proposal_commitment(&proposal.data);
        let storage = self.storage.clone();
        let timer = self
            .metrics
            .as_ref()
            .map(|m| Measurement::start(m.append_proposal.clone()));
        let handle = self.tasks.spawn(async move {
            let signed = SignedProposal {
                data: QuorumProposalWrapper::from(proposal.data),
                signature: proposal.signature,
                _pd: PhantomData,
            };
            loop {
                match storage.append_proposal_wrapper(&signed).await {
                    Ok(()) => {
                        finish_measurement(timer);
                        return Some(StorageOutput::Proposal(view, commitment));
                    },
                    Err(err) => {
                        warn!(%err, "failed to append proposal, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view).or_default().push(handle);
    }

    fn record_action(&mut self, view: ViewNumber, kind: ActionKind) {
        let storage = self.storage.clone();
        let timer = self
            .metrics
            .as_ref()
            .map(|m| Measurement::start(m.record_action.clone()));
        let handle = self.tasks.spawn(async move {
            loop {
                match storage.record_action(view, kind.into()).await {
                    Ok(()) => {
                        finish_measurement(timer);
                        return Some(StorageOutput::Action(view, kind));
                    },
                    Err(err) => {
                        warn!(%err, %view, ?kind, "failed to record action, retrying");
                        sleep(RETRY_DELAY).await;
                    },
                }
            }
        });
        self.handles.entry(view).or_default().push(handle);
    }

    fn append_decided(
        &mut self,
        _leaves: &[Leaf2<T>],
        _cert1: &Certificate1<T>,
        _cert2: Option<&Certificate2<T>>,
        _vid_shares: &[Option<VidDisperseShare2<T>>],
        _states: &[Option<&StateEntry<T>>],
    ) {
        // The node stores decides from the decide events it builds from the same consensus
        // output.
    }

    fn append_service_record(&mut self, _record: &SignedServiceRecord<T>) {
        // The node has no API service to serve them to.
    }

    fn drop_service_records(&mut self, _epoch: EpochNumber) {}

    async fn next(&mut self) -> Result<StorageOutput<T>, Infallible> {
        loop {
            match self.tasks.join_next().await {
                Some(Ok(Some(output))) => return Ok(output),
                Some(Ok(None) | Err(_)) => continue,
                None => return std::future::pending().await,
            }
        }
    }

    /// Payloads are written by tasks of their own, which take any number of them.
    fn is_full(&self) -> bool {
        #[cfg(test)]
        return self.full;
        #[cfg(not(test))]
        false
    }

    fn gc(&mut self, view_number: ViewNumber) {
        let keep = self.handles.split_off(&view_number);
        for handles in self.handles.values() {
            for handle in handles {
                handle.abort();
            }
        }
        self.handles = keep;
    }

    async fn flush(mut self) {
        info!(
            tasks = self.tasks.len(),
            "flushing storage tasks during shutdown"
        );
        while let Some(result) = self.tasks.join_next().await {
            if let Err(err) = result {
                warn!(%err, "storage task failed during shutdown");
            }
        }
        info!("storage flush complete");
    }
}

#[async_trait]
#[cfg(any(test, feature = "testing"))]
impl<T: NodeType> NewProtocolStorage<T> for TestStorage<T> {
    async fn append_high_qc2(&self, high_qc: Certificate1<T>) -> anyhow::Result<()> {
        self.store_high_qc2(high_qc).await
    }

    async fn load_high_qc2(&self) -> anyhow::Result<Option<Certificate1<T>>> {
        Ok(self.high_qc_cloned().await)
    }

    async fn append_boundary_qc2(&self, qc: Certificate1<T>) -> anyhow::Result<()> {
        self.update_boundary_qc2(qc).await
    }

    async fn load_boundary_qc2(&self) -> anyhow::Result<Option<Certificate1<T>>> {
        Ok(self.boundary_qc_cloned().await)
    }
}
