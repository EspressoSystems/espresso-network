pub mod error;
pub(crate) mod metrics;
pub mod timer;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use bon::{Builder, bon};
use committable::{Commitment, Committable};
use hotshot_metrics::Metrics;
use hotshot_types::{
    consensus::{ConsensusMetricsValue, ParticipationTracker},
    data::{
        EpochNumber, Leaf2, QuorumProposalWrapper, VidCommitment, VidCommitment2,
        ViewChangeEvidence2, ViewNumber,
    },
    epoch::EpochLength,
    epoch_membership::EpochMembershipCoordinator,
    initializer::HotShotInitializer,
    message::{Proposal as SignedProposal, UpgradeLock},
    signer::Signer,
    simple_certificate::{
        OneHonestThreshold, SuccessThreshold, TimeoutCertificate2, TimeoutCertificate3,
        TimeoutEvidence, UpgradeCertificate2,
    },
    simple_vote::{HasEpoch, QuorumVote2, TimeoutVote2},
    traits::{
        BlockPayload,
        block_contents::BlockHeader,
        node_implementation::NodeType,
        signature_key::{SignatureKey, StateSignatureKey},
    },
    upgrade_config::UpgradeConfig,
    vote::{HasViewNumber, Vote},
};
use time::OffsetDateTime;
use tokio::{
    select,
    sync::{mpsc, oneshot},
};
use tracing::{debug, error, info, warn};
use versions::Version;

use crate::{
    block::{BlockAndHeaderRequest, BlockBuilder, BlockBuilderConfig},
    cert_fetch::{CertificateFetcher, Wanted},
    cert_serve::CertificateServer,
    cert_verifier::{CertVerifier, CertVerifiers, ValidCert, Verifiable},
    client::{ClientApi, ClientRequest, CoordinatorClient, QueryError},
    consensus::{Consensus, ConsensusInput, ConsensusOutput, DECIDE_BUFFER, GC_MARGIN_VIEWS},
    coordinator::{
        error::{CoordinatorError, ErrorSource, Severity},
        timer::Timer,
    },
    epoch::{EpochManager, EpochRootResult},
    fetch::{Fetcher, Retry},
    helpers::{ViewEpoch, certifies_epoch_root, proposal_commitment, validated_state_cert},
    leader_trace::LeaderTracerHandle,
    logging::{KeyPrefix, KeyPrefixes},
    message::{
        self, BlockMessage, CatchupEvidence, Certificate1, Certificate2, ConsensusMessage, Message,
        MessageType, OpaqueMessage, Proposal, ProposalFetchMessage, ProposalMessage, TimeoutVote,
        TransactionMessage, Validated, Vote2,
        certificate::{
            CertificateFetchMessage, CertificateId, CertificateKind, EpochRootCertificate1,
            FetchedCertificate,
        },
        payload::PayloadFetchMessage,
    },
    network::{Cliquenet, Inbound},
    outbox::Outbox,
    proposal::{MalformedProposal, ProposalValidator, VidShareValidator, well_formed},
    serve::Server,
    state::{HeaderRequest, StateEntry, StateManager, StateManagerOutput},
    storage::{NewProtocolStorage, Storage},
    upgrade::UpgradeProtocol,
    vid::{
        BuiltDispersal, ObtainedPayload, PinnedBy, VidDisperseRequest, VidDisperser,
        VidFragmentAccumulator, VidReconstructor, expected_vid_param,
    },
    vote::{EpochRootTally, SimpleTally, TimeoutTally, UpgradeTally, VoteCollector},
};

/// Views to retain in the VID reconstructor behind the decided view
///
/// A decide can land while an earlier view's payload is still being
/// reconstructed, and GC at the decided view would abort that task.
/// A decide proves a quorum reconstructed the payload
/// so it can be fetched later assuming the quorum includes at
/// least one query node serving catchup.
/// The margin gives in flight reconstruction tasks time to finish, which is
/// cheaper than fetching the payload through catchup.
///
/// Proposals are retained with the same margin: when a reconstruction
/// finishes, `BlockPayloadReconstructed` is only emitted if the proposal
/// (the block header) for that view is still available.
pub(crate) const VID_RECONSTRUCT_GC_MARGIN: u64 = 5;

/// Views to retain in storage GC behind the decided view, so in-flight
/// storage writes for recent views aren't aborted before they persist.
const STORAGE_GC_MARGIN: u64 = 5;

/// Messages naming an epoch further ahead than this are dropped at intake. We
/// could not verify them anyway: an epoch's stake table only materializes by
/// walking the DRB chain, so parking such a message and driving catchup for an
/// arbitrary claimed epoch just burns resources.
/// Within the ceiling, deferred changes verify progressively as catchup
/// advances ([`CertVerifiers::retry_pending`] runs on every DRB arrival).
pub(crate) const EPOCH_CHANGE_LOOKAHEAD: u64 = 3;

/// How many epochs before the node's current one are still accepted.
const EPOCH_CHANGE_LOOKBEHIND: u64 = 1;

pub(crate) const MAX_VIEWS_AHEAD: ViewNumber = ViewNumber::new(30);

#[derive(Builder)]
pub struct Coordinator<T: NodeType, S> {
    membership_coordinator: EpochMembershipCoordinator<T>,
    consensus: Consensus<T>,
    network: Cliquenet<T>,
    state_manager: StateManager<T>,
    #[builder(default)]
    client: CoordinatorClient<T>,
    vid_disperser: VidDisperser<T>,
    vid_reconstructor: VidReconstructor<T>,
    #[builder(default)]
    vid_fragment_accumulator: VidFragmentAccumulator<T>,
    vote1_collector: VoteCollector<T, SimpleTally<T, QuorumVote2<T>, SuccessThreshold>>,
    vote2_collector: VoteCollector<T, SimpleTally<T, Vote2<T>, SuccessThreshold>>,
    timeout_collector: VoteCollector<T, SimpleTally<T, TimeoutVote2<T>, SuccessThreshold>>,
    timeout_one_honest_collector:
        VoteCollector<T, SimpleTally<T, TimeoutVote2<T>, OneHonestThreshold>>,
    timeout3_collector: VoteCollector<T, TimeoutTally<T, SuccessThreshold>>,
    timeout_one_honest3_collector: VoteCollector<T, TimeoutTally<T, OneHonestThreshold>>,
    epoch_root_collector: VoteCollector<T, EpochRootTally<T>>,
    upgrade_vote_collector: VoteCollector<T, UpgradeTally<T>>,
    upgrade_protocol: UpgradeProtocol<T>,
    cert_verifiers: CertVerifiers<T>,
    epoch_manager: EpochManager<T>,
    block_builder: BlockBuilder<T>,
    proposal_validator: ProposalValidator<T>,
    share_validator: VidShareValidator<T>,
    storage: Storage<T, S>,
    #[builder(default)]
    outbox: Outbox<ConsensusOutput<T>>,
    /// Forwards external messages on arrival, independent of consensus inputs.
    external_tx: mpsc::UnboundedSender<OpaqueMessage<T::SignatureKey>>,
    #[builder(default = KeyPrefix::from(consensus.public_key()))]
    node_id: KeyPrefix,
    timer: Timer,
    #[builder(skip)]
    pending_proposal_fetches: PendingProposalFetches<T>,
    #[builder(skip)]
    /// Proposals asked for, with the view this node was in when it last asked.
    requested_missing_proposals: HashMap<ProposalFetchKey<T>, ViewNumber>,
    #[builder(default = Fetcher::new(consensus.signer().clone()))]
    fetcher: Fetcher<T>,
    #[builder(default = Server::new(consensus.signer().clone()))]
    server: Server<T>,
    #[builder(default)]
    cert_fetcher: CertificateFetcher<T>,
    #[builder(default)]
    cert_server: CertificateServer<T>,
    #[builder(skip)]
    da_payloads: BTreeMap<(ViewNumber, VidCommitment2), PendingDa<T>>,
    /// Dispersals the block builder computed, until consensus asks to disperse their block.
    #[builder(skip)]
    built_dispersals: BTreeMap<(ViewNumber, EpochNumber, VidCommitment2), BuiltDispersal<T>>,
    metrics: Option<metrics::Metrics>,
    #[builder(default)]
    participation: ParticipationTracker<T>,
    #[builder(skip)]
    voted_view: Option<ViewNumber>,
    /// View of the last timer fire that counted towards participation and
    /// timeout metrics, so a re-fire for the same (stuck) view doesn't
    /// double-count it.
    #[builder(skip)]
    last_timeout_view: Option<ViewNumber>,
    #[builder(skip)]
    view_started: Option<(ViewNumber, EpochNumber, Instant)>,
    #[builder(skip)]
    proposal_received_at: Option<(ViewNumber, Instant)>,
    #[builder(skip)]
    invalid_certs_at_decide: u64,
    #[builder(skip)]
    payload_txn_bytes: BTreeMap<ViewNumber, usize>,
}

#[bon]
impl<T, S> Coordinator<T, S>
where
    T: NodeType,
    S: NewProtocolStorage<T>,
{
    #[builder(builder_type = CoordinatorMaker, finish_fn = make)]
    #[allow(clippy::too_many_arguments)]
    pub fn maker(
        membership_coordinator: EpochMembershipCoordinator<T>,
        network: Cliquenet<T>,
        initializer: &HotShotInitializer<T>,
        upgrade_lock: UpgradeLock<T>,
        private_key: <T::SignatureKey as SignatureKey>::PrivateKey,
        state_private_key: <T::StateSignatureKey as StateSignatureKey>::StatePrivateKey,
        stake_table_capacity: usize,
        timeout_duration: Duration,
        empty_block_delay: Duration,
        block_sizes: BTreeMap<Version, u64>,
        storage: S,
        metrics: &dyn Metrics,
        consensus_metrics: ConsensusMetricsValue,
        /// Locked QC persisted on a prior run; restored so the lock survives restart.
        locked_qc: Option<Certificate1<T>>,
        /// Boundary certificate persisted on a prior run (see
        /// [`ConsensusOutput::PersistBoundaryQc`]).
        boundary_qc: Option<Certificate1<T>>,
        /// `Certificate2` of the anchor persisted on a prior run.
        anchor_cert2: Option<Certificate2<T>>,
        upgrade_config: UpgradeConfig,
        leader_tracer: Option<LeaderTracerHandle>,
        external_tx: mpsc::UnboundedSender<OpaqueMessage<T::SignatureKey>>,
    ) -> Self {
        let signer = Signer::new(private_key, membership_coordinator.clone());
        let mut consensus = Consensus::new(
            membership_coordinator.clone(),
            signer.clone(),
            state_private_key,
            stake_table_capacity,
            upgrade_lock.clone(),
            initializer.anchor_leaf().clone(),
            membership_coordinator.epoch_length(),
        );
        consensus.set_tracer(leader_tracer.clone());

        let anchor_leaf = initializer.anchor_leaf();
        let anchor_view = anchor_leaf.view_number();
        let anchor_epoch = anchor_leaf
            .epoch(membership_coordinator.epoch_length().get())
            .unwrap_or(EpochNumber::genesis());
        let cert1 = initializer.high_qc().clone();
        let parent_proposal = message::Proposal {
            block_header: anchor_leaf.block_header().clone(),
            view_number: anchor_view,
            epoch: anchor_epoch,
            justify_qc: anchor_leaf.justify_qc().clone(),
            next_epoch_justify_qc: None,
            upgrade_certificate: anchor_leaf
                .upgrade_certificate()
                .cloned()
                .map(|cert| UpgradeCertificate2::restore_epoch(cert, anchor_epoch)),
            view_change_evidence: anchor_leaf
                .view_change_evidence
                .clone()
                .and_then(ViewChangeEvidence2::timeout_evidence),
            next_drb_result: anchor_leaf.next_drb_result,
            state_cert: None,
        };

        let coordinator_metrics = metrics
            .is_recording()
            .then(|| metrics::Metrics::new(consensus_metrics));

        let mut state_manager = StateManager::new(
            Arc::new(initializer.instance_state().clone()),
            upgrade_lock.clone(),
        )
        .with_metrics(
            coordinator_metrics.as_ref().map(|m| {
                m.consensus
                    .validate_and_apply_header_duration
                    .clone()
                    .into()
            }),
            coordinator_metrics
                .as_ref()
                .map(|m| m.consensus.update_leaf_duration.clone().into()),
        );
        // Seed `from_header` stubs for restored undecided proposals so a child
        // proposal can be validated; anchor seeded last so its state wins.
        for p in initializer.saved_proposals().values() {
            state_manager.seed_from_header(message::Proposal::from(p.data.clone()));
        }
        state_manager.seed_state(
            anchor_view,
            initializer.anchor_state().clone(),
            anchor_leaf.clone(),
        );
        // The anchor leaf and persisted proposals are blocks this node had
        // reconstructed before it went down, so treat them as reconstructed on
        // restart
        let reconstructed_blocks =
            std::iter::once((anchor_view, anchor_leaf.block_header().clone()))
                .chain(
                    initializer
                        .saved_proposals()
                        .iter()
                        .map(|(view, p)| (*view, p.data.block_header().clone())),
                )
                .filter_map(|(view, header)| match header.payload_commitment() {
                    VidCommitment::V2(commitment) => Some((view, commitment)),
                    _ => None,
                });
        // Seed every persisted proposal before `seed_parent` so its authoritative anchor wins.
        // Those a peer accepts are kept signed, so this node can serve them
        // to a peer fetching them, as one fetching an epoch's boundary block
        // for a re-vote. The others are restored but not served.
        let (signed, unsigned): (Vec<_>, Vec<_>) = initializer
            .saved_proposals()
            .values()
            .map(|p| {
                restored_proposal(
                    p,
                    anchor_cert2.as_ref(),
                    membership_coordinator.epoch_length(),
                )
            })
            .partition(|p| match servable(&membership_coordinator, p) {
                Ok(()) => true,
                Err(err) => {
                    warn!(view = %p.data.view_number, %err, "not serving stored proposal");
                    false
                },
            });
        consensus.seed_signed_proposals(signed);
        consensus.seed_proposals(unsigned.into_iter().map(|p| p.data));
        // `seed_parent` sets the current epoch from the anchor proposal;
        // `resume_from_restart` enters the view after the high QC and bars
        // voting and proposing in every view the node may have acted in
        // before it went down.
        consensus.seed_parent(cert1, parent_proposal, reconstructed_blocks);
        // Restore the persisted lock; it can be newer than the anchor QC, so
        // this must run after `seed_parent`.
        if let Some(locked_qc) = locked_qc {
            consensus.seed_locked_cert(locked_qc);
        }
        if let Some(boundary_qc) = boundary_qc {
            consensus.seed_boundary_cert(boundary_qc);
        }
        if let Some(anchor_cert2) = anchor_cert2 {
            consensus.seed_anchor_cert2(anchor_cert2);
        }
        // Covers a crash between deciding an upgrade and persisting its
        // certificate. A certificate for another target would make
        // `UpgradeLock::version` fail on every view. Restored before
        // `resume_from_restart`, which reads the version of the views it bars.
        if upgrade_lock.decided_upgrade_cert().is_none()
            && let Some(cert) = anchor_leaf.upgrade_certificate()
            && anchor_view <= cert.data.decide_by
            && cert.data.new_version == upgrade_lock.upgrade().target
        {
            info!(
                view = %anchor_view,
                new_version = %cert.data.new_version,
                "restoring decided upgrade certificate from the anchor leaf"
            );
            upgrade_lock.set_decided_upgrade_cert(cert.clone());
        }

        consensus.resume_from_restart(
            anchor_view,
            initializer.start_view(),
            initializer.last_actioned_view(),
        );
        if let Some(state_cert) = initializer.state_cert().cloned() {
            consensus.seed_state_cert(state_cert);
        }

        let participation = ParticipationTracker::new(&membership_coordinator, anchor_epoch);

        let mut vid_disperser = VidDisperser::new(
            membership_coordinator.clone(),
            network.sender().clone(),
            signer.clone(),
        )
        .with_metrics(
            coordinator_metrics
                .as_ref()
                .map(|m| m.consensus.vid_disperse_duration.clone().into()),
        );
        vid_disperser.set_tracer(leader_tracer.clone());
        let mut vid_reconstructor = VidReconstructor::new();
        vid_reconstructor.set_tracer(leader_tracer.clone());

        let lock = upgrade_lock.clone();
        let genesis_qc = consensus.cert1_at(ViewNumber::genesis()).cloned();

        Self::builder()
            .consensus(consensus)
            .network(network)
            .state_manager(state_manager)
            .vid_disperser(vid_disperser)
            .vid_reconstructor(vid_reconstructor)
            .vote1_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .vote2_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .timeout_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .timeout_one_honest_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .timeout3_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .timeout_one_honest3_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .epoch_root_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .upgrade_vote_collector(VoteCollector::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .upgrade_protocol(UpgradeProtocol::new(
                upgrade_config,
                lock.clone(),
                signer.clone(),
            ))
            .cert_verifiers(CertVerifiers::new(
                membership_coordinator.clone(),
                lock.clone(),
            ))
            .epoch_manager(EpochManager::new(
                membership_coordinator.epoch_length(),
                membership_coordinator.clone(),
            ))
            .block_builder(
                BlockBuilder::new(
                    Arc::new(initializer.instance_state().clone()),
                    membership_coordinator.clone(),
                    BlockBuilderConfig {
                        empty_block_delay,
                        block_sizes,
                        ..BlockBuilderConfig::default()
                    },
                    upgrade_lock.clone(),
                )
                .with_metrics(
                    coordinator_metrics
                        .as_ref()
                        .map(|m| m.consensus.block_commitments_duration.clone().into()),
                )
                .with_tracer(leader_tracer),
            )
            .proposal_validator(ProposalValidator::new(
                membership_coordinator.clone(),
                membership_coordinator.epoch_length(),
                upgrade_lock.clone(),
                genesis_qc.as_ref(),
            ))
            .share_validator(VidShareValidator::new(
                membership_coordinator.clone(),
                membership_coordinator.epoch_length(),
                upgrade_lock,
            ))
            .storage(Storage::new(storage, signer).with_metrics(metrics))
            .membership_coordinator(membership_coordinator)
            .timer(Timer::new(timeout_duration, anchor_view))
            .maybe_metrics(coordinator_metrics)
            .participation(participation)
            .external_tx(external_tx)
            .build()
    }

    /// Emit `ViewChanged` for the view consensus is in and, if leader, a
    /// `RequestBlockAndHeader`.
    ///
    /// `Consensus::resume_from_restart` must have placed consensus in that
    /// view: a new `Consensus` is in the genesis view, which is no view to
    /// start in.
    pub fn start(&mut self) {
        let view = self.consensus.current_view();
        let parent_view = ViewNumber::new(view.saturating_sub(1));
        // Client requests are served before the outbox reaches the builder, so it must know the
        // view before that first `ViewChanged`.
        self.block_builder.start_at(view);
        let epoch = self.consensus.current_epoch();

        if self.consensus.last_decided_leaf().view_number() == ViewNumber::genesis() {
            // Genesis DA never flows through the normal block-builder path.
            let genesis_leaf = self.consensus.last_decided_leaf().clone();
            let (payload, metadata) = T::BlockPayload::empty();
            self.storage.append_da(
                ViewNumber::genesis(),
                EpochNumber::genesis(),
                payload,
                metadata,
                genesis_leaf.payload_commitment(),
            );

            // Emit `LeafDecided` for genesis so persistence sees the header.
            self.outbox.push_back(ConsensusOutput::LeafDecided {
                leaves: vec![genesis_leaf],
                cert1: self
                    .consensus
                    .cert1_at(ViewNumber::genesis())
                    .cloned()
                    .expect("genesis cert1 must be seeded"),
                cert2: None,
                vid_shares: vec![None],
            });
        }

        self.outbox
            .push_back(ConsensusOutput::ViewChanged(view, epoch));

        if let Some(leader) = self.leader(view, epoch)
            && leader == *self.consensus.signer().id(Some(epoch))
        {
            // No parent proposal when restarting past the anchor view: the
            // node cannot propose off the anchor for a later view; the
            // timeout path takes over instead.
            if let Some(parent_proposal) = self.consensus.proposal_at(parent_view).cloned() {
                self.consensus.push_block_request(
                    BlockAndHeaderRequest {
                        view,
                        epoch,
                        parent_proposal,
                    },
                    &mut self.outbox,
                );
            }
        }
    }

    pub async fn stop(mut self) {
        futures::join!(self.network.shutdown(), self.storage.flush());
    }

    pub async fn next_consensus_input(&mut self) -> Result<ConsensusInput<T>, CoordinatorError> {
        loop {
            select! {
                message = self.network.receive() => match message {
                    Ok(m) => {
                        if let Some(input) = self.on_network_message(m) {
                            return Ok(input)
                        }
                    }
                    Err(e) => {
                        return Err(CoordinatorError::from(e).context("network receive"))
                    }
                },
                () = &mut self.timer => {
                    let view = self.timer.view();
                    let epoch = self.consensus.current_epoch();
                    // Re-arm for the same view: a node stuck exactly at TC2
                    // threshold can lose its only timeout-vote broadcast, so
                    // the vote is re-sent every timeout period until the
                    // view advances.
                    self.timer.reset();
                    let stats = self.vote1_collector.stats(view);
                    if stats.is_empty() {
                        warn!(%view, %epoch, "timeout: no vote1 received for this view");
                    }
                    for (voted_epoch, stats) in stats {
                        match stats.stake {
                            Some((stake, threshold)) => warn!(
                                %view, %epoch, %voted_epoch,
                                signers = %stats.signers, %stake, %threshold,
                                "timeout: vote1 stake observed (deduped by signer)"
                            ),
                            None => warn!(
                                %view, %epoch, %voted_epoch,
                                signers = %stats.signers,
                                "timeout: vote1 received, but the epoch's stake table is gone"
                            ),
                        }
                    }
                    let input = ConsensusInput::Timeout(view);
                    if self.last_timeout_view != Some(view) {
                        self.last_timeout_view = Some(view);
                        let leader = self.leader(view, epoch);
                        if let Some(leader) = leader.clone() {
                            self.participation.leader_missed(leader, epoch);
                        }
                        if let Some(m) = &self.metrics {
                            m.consensus.number_of_timeouts.add(1);
                            if leader.as_ref() == Some(self.consensus.signer().id(Some(epoch))) {
                                m.consensus.number_of_timeouts_as_leader.add(1);
                            }
                        }
                    }
                    return Ok(input)
                }
                Some(output) = self.state_manager.next() => {
                    if let Some(input) = self.on_state_manager_output(output) {
                        return Ok(input)
                    }
                }
                Some(request) = self.client.next_request() => {
                    if let Err(err) = self.on_client_request(request) {
                        error!(%err, "error while handling client request");
                    }
                }
                Some(tcert) = self.timeout_collector.next() => {
                    self.cert_verifiers
                        .timeout
                        .mark_completed(tcert.view_number(), tcert.epoch());
                    return Ok(ConsensusInput::TimeoutCertificate(tcert.map(TimeoutEvidence::V2)))
                }
                Some(tcert) = self.timeout3_collector.next() => {
                    self.cert_verifiers
                        .timeout3
                        .mark_completed(tcert.view_number(), tcert.epoch());
                    return Ok(ConsensusInput::TimeoutCertificate(tcert.map(TimeoutEvidence::V3)))
                }
                // The epoch these certificates name is the one the remote
                // stake voted under, and is deliberately dropped: what the
                // threshold attests to is that the view timed out, and the
                // node answers under its own committee.
                Some(out) = self.timeout_one_honest_collector.next() => {
                    return Ok(ConsensusInput::TimeoutOneHonest(out.view_number()))
                }
                Some(out) = self.timeout_one_honest3_collector.next() => {
                    return Ok(ConsensusInput::TimeoutOneHonest(out.view_number()))
                }
                Some(cert1) = self.vote1_collector.next() => {
                    self.cert_verifiers
                        .cert1
                        .mark_completed(ViewEpoch(cert1.view_number(), cert1.epoch()));
                    return Ok(ConsensusInput::Certificate1(cert1))
                }
                Some(cert2) = self.vote2_collector.next() => {
                    self.cert_verifiers
                        .cert2
                        .mark_completed(ViewEpoch(cert2.view_number(), cert2.epoch()));
                    return Ok(ConsensusInput::Certificate2(cert2))
                }
                Some(cert1) = self.cert_verifiers.cert1.next() => {
                    // The epoch-root collector keeps tallying: its state
                    // certificate only forms locally, and consensus dedupes
                    // the cert1 it carries.
                    self.vote1_collector.mark_completed(cert1.view_number(), cert1.epoch());
                    return Ok(ConsensusInput::Certificate1(cert1))
                }
                Some(cert2) = self.cert_verifiers.cert2.next() => {
                    self.vote2_collector.mark_completed(cert2.view_number(), cert2.epoch());
                    return Ok(ConsensusInput::Certificate2(cert2))
                }
                Some(root) = self.cert_verifiers.epoch_root.next() => {
                    let (view, epoch) = (root.view_number(), root.epoch());
                    self.cert_verifiers.cert1.mark_completed(ViewEpoch(view, epoch));
                    self.epoch_root_collector.mark_completed(view, epoch);
                    let EpochRootCertificate1 { cert1, state_cert } = root.into_cert();
                    // Verified with the certificate, which binds the view and
                    // epoch it is stored under, as `validated_state_cert` does
                    // for one a proposal carries.
                    self.storage
                        .append_state_cert(state_cert.view_number(), state_cert.clone());
                    let cert1 = ValidCert::new(cert1, epoch);
                    return Ok(ConsensusInput::EpochRootCertificates { cert1, state_cert })
                }
                Some(tc) = self.cert_verifiers.timeout.next() => {
                    self.timeout_collector.mark_completed(tc.view_number(), tc.epoch());
                    return Ok(ConsensusInput::TimeoutCertificate(tc.map(TimeoutEvidence::V2)))
                }
                Some(tc) = self.cert_verifiers.timeout3.next() => {
                    self.timeout3_collector.mark_completed(tc.view_number(), tc.epoch());
                    return Ok(ConsensusInput::TimeoutCertificate(tc.map(TimeoutEvidence::V3)))
                }
                Some(cert1) = self.cert_verifiers.advance.next() => {
                    return Ok(ConsensusInput::AdvanceView(cert1))
                }
                Some(revote) = self.cert_verifiers.revote.next() => {
                    return Ok(ConsensusInput::ReVote(revote.into_cert()))
                }
                Some(epoch_change) = self.cert_verifiers.epoch_change.next() => {
                    let epoch_change = epoch_change.into_cert();
                    // The boundary leaf is final (Cert1 + Cert2), so seed a
                    // commitment-only state for it: a validator whose
                    // membership starts at this boundary can then build and
                    // validate the new epoch's first proposals via catchup.
                    self.state_manager
                        .seed_from_header(epoch_change.proposal.clone());
                    return Ok(ConsensusInput::EpochChange(epoch_change))
                }
                () = self.cert_fetcher.due() => self.request_certificates(),
                Some(cert) = self.upgrade_vote_collector.next() => {
                    return Ok(ConsensusInput::UpgradeCertificateFormed(cert))
                }
                Some((cert1, state_cert)) = self.epoch_root_collector.next() => {
                    let key = ViewEpoch(cert1.view_number(), cert1.epoch());
                    self.cert_verifiers.cert1.mark_completed(key);
                    self.cert_verifiers.epoch_root.mark_completed(key);
                    self.storage
                        .append_state_cert(state_cert.view_number(), state_cert.clone());
                    return Ok(ConsensusInput::EpochRootCertificates { cert1, state_cert })
                }
                Some(item) = self.share_validator.next() => match item {
                    Ok(vid_share) => {
                        return Ok(ConsensusInput::VidShare(vid_share))
                    },
                    Err(e) => {
                        return Err(CoordinatorError::regular(e).context("vid share validation"))
                    }
                },
                Some(item) = self.proposal_validator.next() => match item {
                    Ok(validated) if validated.fetched => {
                        return Ok(ConsensusInput::FetchedProposal(validated.message))
                    }
                    Ok(validated) => {
                        // Refresh the network's peer set when a proposal is validated.
                        let epoch = validated.message.proposal.data.epoch;
                        self.bump_network_epoch(epoch);
                        return Ok(ConsensusInput::Proposal(validated.sender, validated.message))
                    }
                    Err(e) => {
                        return Err(CoordinatorError::regular(e).context("proposal validation"))
                    }
                },
                Some(item) = self.block_builder.next() => match item {
                    Ok(mut block) => {
                        self.state_manager.request_header(HeaderRequest::from(&block));
                        let epoch = block.epoch;
                        let manifest = block.manifest.clone();
                        // Retain the payload and persist it when consensus proposes this
                        // exact block (cf. SendProposal):
                        self.da_payloads.insert(
                            (block.view, block.payload_commitment),
                            PendingDa {
                                epoch: block.epoch,
                                payload: block.payload.payload.clone(),
                                metadata: block.payload.metadata.clone(),
                                hashes: manifest.hashes.clone(),
                            },
                        );
                        // We built this block; skip reconstructing it from our own loopback share.
                        self.vid_reconstructor.retire_view(block.view);
                        // A leader of several views builds a copy sent for a later one into this
                        // block, so a transaction here can be sent from `block.view - 1`, and its
                        // other copies can sit with the leaders of the next `fanout` views.
                        let holders = self.upcoming_leaders(
                            block.view + 1,
                            self.block_builder.fanout().get(),
                            epoch,
                        );
                        for (_, leader) in holders {
                            self.unicast_in(
                                self.slot_for(block.view),
                                &leader,
                                MessageType::Block(BlockMessage::DedupManifest(manifest.clone())),
                                "leader unicast",
                            )?;
                        }
                        // Held only now, as an error above drops the block: consensus asks to
                        // disperse every block it is given, and that request takes it back.
                        if let Some(dispersal) = block.dispersal.take() {
                            self.built_dispersals.insert(
                                (block.view, epoch, block.payload_commitment),
                                dispersal,
                            );
                        }
                        return Ok(block.into())
                    }
                    Err(err) => {
                        return Err(CoordinatorError::regular(err).context("block building"))
                    }
                },
                Some(item) = self.vid_disperser.next() => match item {
                    Ok(out) => {
                        return Ok(ConsensusInput::VidDisperseCreated(out.view, out.payload_commitment))
                    }
                    Err(err) => {
                        return Err(CoordinatorError::from(err).context("vid disperse"))
                    }
                },
                Some(item) = self.vid_reconstructor.next() => match item {
                    Ok(out) => {
                        return Ok(self.on_payload_obtained(out))
                    }
                    Err(err) => {
                        return Err(CoordinatorError::regular(err).context("vid reconstruction"))
                    }
                },
                Some(out) = self.fetcher.next() => {
                    if self.consensus.is_reconstructed(out.view, out.payload_commitment) {
                        continue
                    }
                    self.vid_reconstructor.retire_view(out.view);
                    return Ok(self.on_payload_obtained(out))
                },
                Some(stored) = self.storage.next() => {
                    return Ok(ConsensusInput::Stored(stored))
                },
                Some(result) = self.epoch_manager.next() => match result {
                    Ok(EpochRootResult::DrbResult(epoch, drb_result)) => {
                        self.vote1_collector.retry_pending_votes();
                        self.vote2_collector.retry_pending_votes();
                        self.timeout_collector.retry_pending_votes();
                        self.timeout_one_honest_collector.retry_pending_votes();
                        self.timeout3_collector.retry_pending_votes();
                        self.timeout_one_honest3_collector.retry_pending_votes();
                        self.epoch_root_collector.retry_pending_votes();
                        self.upgrade_vote_collector.retry_pending_votes();
                        self.cert_verifiers.retry_pending(|e| self.epoch_manager.request_drb_result(e));
                        return Ok(ConsensusInput::DrbResult(epoch, drb_result))
                    }
                    Err(failure) => {
                        // Catchup/compute failed. The epoch manager clears
                        // the pending guard; consensus's `maybe_propose`
                        // will re-request the DRB when it next tries to
                        // build a transition proposal and finds it missing.
                        warn!(err = %failure.error, epoch = %failure.epoch, "DRB request failed");
                        continue;
                    }
                },
                else => {
                    return Err(CoordinatorError::critical(ErrorSource::NoInput))
                }
            }
        }
    }

    fn on_payload_obtained(&mut self, out: ObtainedPayload<T>) -> ConsensusInput<T> {
        self.server
            .retain(out.view, out.epoch, out.payload_commitment, &out.payload);
        self.payload_txn_bytes
            .insert(out.view, out.payload.txn_bytes());
        self.block_builder.on_block_reconstructed(
            out.view,
            out.payload_commitment,
            out.tx_commitments,
        );
        self.storage.append_da(
            out.view,
            out.epoch,
            out.payload.clone(),
            out.metadata.clone(),
            VidCommitment::V2(out.payload_commitment),
        );
        // Only pair the payload with a header that commits to it.
        if let Some(proposal) = self
            .consensus
            .proposal_with_payload(out.view, out.payload_commitment)
        {
            self.outbox
                .push_back(ConsensusOutput::BlockPayloadReconstructed {
                    view: out.view,
                    header: proposal.block_header.clone(),
                    payload: Arc::new(out.payload.clone()),
                });
        } else if self.consensus.proposal_at(out.view).is_some() {
            warn!(
                view = %out.view,
                obtained = %out.payload_commitment,
                "payload commitment does not match a proposal header"
            );
        }
        ConsensusInput::BlockReconstructed {
            view: out.view,
            payload_commitment: out.payload_commitment,
            payload: out.payload,
        }
    }

    pub fn apply_consensus(&mut self, input: ConsensusInput<T>) {
        self.consensus.apply(input, &mut self.outbox)
    }

    pub fn process_consensus_output(
        &mut self,
        output: ConsensusOutput<T>,
    ) -> Result<(), CoordinatorError> {
        let node = self.node_id;
        match output {
            ConsensusOutput::RequestState(state_request) => {
                debug!(
                    %node,
                    view = %state_request.view,
                    epoch = %state_request.epoch,
                    block = %state_request.block,
                    "request state validation"
                );
                self.state_manager.request_state(state_request);
            },
            ConsensusOutput::RequestVidDisperse {
                view,
                epoch,
                payload,
                metadata,
                payload_commitment,
            } => {
                debug!(%node, %view, %epoch, "request vid disperse");
                let built = self
                    .built_dispersals
                    .remove(&(view, epoch, payload_commitment));
                self.vid_disperser.request_vid_disperse(
                    VidDisperseRequest {
                        view,
                        epoch,
                        block: payload,
                        metadata,
                        payload_commitment,
                    },
                    built,
                );
            },
            ConsensusOutput::RequestDrbResult(epoch) => {
                debug!(%node, %epoch, "request drb result");
                self.epoch_manager.request_drb_result(epoch);
            },
            ConsensusOutput::LeafDecided { leaves, cert1, .. } => {
                info!(
                    %node,
                    view = %cert1.view_number(),
                    epoch = ?cert1.epoch().map(|e| *e),
                    leaves = leaves.len(),
                    "leaves decided"
                );
                self.on_decide_metrics(&leaves);
                self.block_builder
                    .on_blocks_decided(leaves.iter().filter_map(|leaf| {
                        // New-protocol headers always carry a V2 commitment.
                        match leaf.block_header().payload_commitment() {
                            VidCommitment::V2(commit) => Some((leaf.view_number(), commit)),
                            VidCommitment::V0(_) | VidCommitment::V1(_) => None,
                        }
                    }));
                // `leaves` is ordered newest first.
                //  Garbage collect the data for views < decided view
                if let Some(newest) = leaves.first() {
                    let gc_view = newest.view_number();
                    let gc_epoch = newest.justify_qc().epoch().unwrap_or_default();
                    self.gc(gc_epoch, GcScope::Decided(gc_view))?;
                    // A gap-fill decide trails the decided view; gc already covered its leaves.
                    if gc_view == self.consensus.last_decided_view() {
                        self.state_manager.seed_decided(newest.clone());
                    }
                }
                for leaf in leaves.into_iter().rev() {
                    self.participation
                        .on_leaf_decided(&leaf, &self.membership_coordinator);
                    self.epoch_manager.handle_leaf_decided(leaf);
                }
            },
            ConsensusOutput::LockUpdated(view) => {
                debug!(%node, %view, "lock updated");
                self.server.lock_moved(view);
            },
            ConsensusOutput::RequestMissingProposal { view, leaf_commit } => {
                debug!(%node, %view, "request missing proposal");
                if let Err(err) = self.request_missing_proposal(view, leaf_commit) {
                    warn!(%node, %view, %err, "failed to request missing proposal");
                }
            },
            ConsensusOutput::RequestMissingPayload {
                view,
                payload_commitment,
            } => {
                debug!(%node, %view, "request missing payload");
                if let Some((peer, request)) = self.fetcher.request(
                    view,
                    payload_commitment,
                    Retry::NewRound,
                    &self.consensus,
                    &self.membership_coordinator,
                ) {
                    self.unicast_in(self.slot_for(view), &peer, request, "payload request")?;
                }
            },
            ConsensusOutput::RequestBlockAndHeader(request) => {
                debug!(
                    %node,
                    view = %request.view,
                    epoch = %request.epoch,
                    "request block and header"
                );
                self.block_builder.request_block(request);
            },
            ConsensusOutput::RecordAction(view, kind) => {
                debug!(%node, %view, ?kind, "record action");
                self.storage.record_action(view, kind);
            },
            ConsensusOutput::PersistProposal(proposal) => {
                let view = proposal.data.view_number;
                debug!(%node, %view, "persist proposal");
                self.storage.append_proposal(proposal.clone());
                // Two blocks can be built for one view. Here we know which one
                // wins and we persist just that one:
                if let VidCommitment::V2(commit) = proposal.data.block_header.payload_commitment() {
                    if let Some(da) = self.da_payloads.remove(&(view, commit)) {
                        self.payload_txn_bytes.insert(view, da.payload.txn_bytes());
                        if let Some(m) = &self.metrics
                            && da.payload.transactions(&da.metadata).next().is_none()
                        {
                            m.consensus.number_of_empty_blocks_proposed.add(1);
                        }
                        // A leader never reconstructs its own block, and a block it built
                        // but did not propose puts nothing on the chain, so this is where
                        // it records the block's transactions.
                        self.block_builder
                            .on_block_reconstructed(view, commit, da.hashes);
                        self.storage.append_da(
                            view,
                            da.epoch,
                            da.payload,
                            da.metadata,
                            VidCommitment::V2(commit),
                        );
                    } else {
                        warn!(%node, %view, "no payload for proposed block");
                    }
                }
            },
            ConsensusOutput::ProposalPaired {
                proposal,
                vid_share,
            } => {
                let view = proposal.data.view_number;
                debug!(%node, %view, "proposal paired with vid share");
                self.storage.append_vid(vid_share.clone());
                self.storage.append_proposal(proposal.clone());
                // Same gate as the in-memory store in `Consensus::apply`: persisting
                // unconditionally writes a `state_cert` row under a view the sender
                // chose, which decide promotes into `finalized_state_cert` under the
                // cert's own epoch. That table is what `load_state_cert` seeds consensus
                // from on restart (highest epoch wins) and what `load_state_cert_by_epoch`
                // serves.
                if let Some(state_cert) =
                    validated_state_cert(&proposal.data, self.consensus.epoch_length)
                {
                    self.storage
                        .append_state_cert(state_cert.view_number(), state_cert.clone());
                }
                self.notify_vid_reconstructor(&proposal.data, PinnedBy::Leader);
                let me = self.consensus.signer().id(vid_share.target_epoch).clone();
                self.vid_reconstructor.handle_vid_share(me, vid_share);
            },
            ConsensusOutput::SendProposal(proposal) => {
                let view = proposal.data.view_number;
                let epoch = proposal.data.epoch;
                let block = proposal.data.block_header.block_number();
                info!(%node, %view, %epoch, %block, "send proposal");
                if let Some(m) = &self.metrics
                    && proposal.data.view_change_evidence.is_none()
                    && let Some((prev_view, received_at)) = self.proposal_received_at
                    && (*prev_view).checked_add(1) == Some(*view)
                {
                    m.consensus
                        .previous_proposal_to_proposal_time
                        .add_point(received_at.elapsed().as_millis() as f64);
                }
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::ProposalBroadcastStart
                );
                if let Err(err) = self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::Proposal(ProposalMessage::validated(proposal.clone())),
                    "proposal broadcast",
                ) {
                    if err.severity == Severity::Critical {
                        return Err(err);
                    } else {
                        warn!(%node, %err, "network error while broadcasting proposal")
                    }
                }
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::ProposalBroadcastEnd
                );
            },
            ConsensusOutput::SendTimeoutVote(vote, evidence) => {
                let view = vote.view_number();
                debug!(
                    %node, %view,
                    has_evidence = evidence.is_some(),
                    "send timeout vote"
                );
                let message = match vote {
                    TimeoutVote::V2(vote) => {
                        ConsensusMessage::TimeoutVote(message::TimeoutVoteMessage {
                            vote,
                            evidence,
                        })
                    },
                    TimeoutVote::V3(ballot) => ConsensusMessage::TimeoutVote3(
                        message::TimeoutVoteMessage3::new(ballot, evidence),
                    ),
                };
                self.broadcast_in(self.slot_for(view), message, "broadcast timeout vote")?
            },
            ConsensusOutput::SendReVote(revote) => {
                info!(
                    %node,
                    view = %revote.revote.view,
                    epoch = %revote.revote.epoch,
                    block_view = %revote.revote.cert1.view_number(),
                    "send re-vote request"
                );
                self.broadcast_in(
                    self.slot_for(revote.revote.view),
                    ConsensusMessage::ReVote(revote),
                    "broadcast re-vote request",
                )?
            },
            ConsensusOutput::SendTimeoutCertificate(tc, view, epoch) => {
                debug!(
                    %node, %view, %epoch,
                    cert_view = %tc.view_number(),
                    "send timeout certificate"
                );
                let consensus_message = match tc {
                    TimeoutEvidence::V2(cert) => ConsensusMessage::TimeoutCertificate(cert),
                    TimeoutEvidence::V3(cert) => ConsensusMessage::TimeoutCertificate3(cert),
                };
                // To every node: consensus sends on only a certificate that took
                // this node out of the view without its own vote, which the nodes
                // still there may lack.
                self.broadcast_in(
                    self.slot_for(view),
                    consensus_message,
                    "broadcast timeout certificate",
                )?
            },
            ConsensusOutput::SendVote1(vote1) => {
                let view = vote1.vote.view_number();
                debug!(
                    %node, %view,
                    epoch_root = vote1.state_vote.is_some(),
                    "send vote1"
                );
                self.record_voted_view(view);
                if let Some(epoch) = vote1.vote.data.epoch
                    && let Some(leader) = self.leader(view, epoch)
                {
                    self.participation.leader_proposed(leader, epoch);
                }
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::Vote1VMinus1BroadcastStart
                );
                let r = self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::Vote1(vote1),
                    "broadcast vote1",
                );
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::Vote1VMinus1BroadcastEnd
                );
                r?
            },
            ConsensusOutput::BroadcastVidShare(share) => {
                let view = share.view_number();
                debug!(%node, %view, "send vid share");
                self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::VidShareBroadcast(share),
                    "broadcast vid share",
                )?
            },
            ConsensusOutput::SendVote2(vote2) => {
                let view = vote2.view_number();
                debug!(%node, %view, "send vote2");
                self.record_voted_view(view);
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::Vote2VMinus1BroadcastStart
                );
                let r = self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::Vote2(vote2),
                    "broadcast vote2",
                );
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::Vote2VMinus1BroadcastEnd
                );
                r?
            },
            ConsensusOutput::PersistBoundaryQc(qc) => {
                debug!(%node, view = %qc.view_number(), "persist boundary qc");
                self.storage.append_boundary_qc2(qc);
            },
            ConsensusOutput::PersistHighQc(high_qc) => {
                debug!(%node, view = %high_qc.view_number(), "persist high qc");
                self.storage.append_high_qc2(high_qc);
            },
            ConsensusOutput::SendEpochChange(epoch_change) => {
                let view = epoch_change.cert1.view_number();
                info!(
                    %node,
                    %view,
                    epoch = ?epoch_change.cert1.epoch().map(|e| *e),
                    "send epoch change"
                );
                // A node that decided the boundary from broadcast Cert2s needs
                // the boundary state seeded just like a receiver of an
                // EpochChangeMessage; for members this is a no-op.
                self.state_manager
                    .seed_from_header(epoch_change.proposal.clone());
                self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::EpochChange(epoch_change),
                    "broadcast epoch change",
                )?
            },
            ConsensusOutput::SendCertificate1(cert1) => {
                let view = cert1.view_number();
                debug!(
                    %node,
                    %view,
                    epoch = ?cert1.epoch().map(|e| *e),
                    "send certificate1"
                );
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::Cert1VMinus1BroadcastStart
                );
                let me = self.own_key(cert1.epoch()).clone();
                let r = self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::Certificate1(cert1, me),
                    "broadcast certificate1",
                );
                crate::trace_leader_event!(
                    self.consensus.tracer,
                    view,
                    crate::leader_trace::LeaderEvent::Cert1VMinus1BroadcastEnd
                );
                r?
            },
            ConsensusOutput::SendCertificate2(cert2) => {
                let view = cert2.view_number();
                debug!(
                    %node,
                    %view,
                    epoch = ?cert2.epoch().map(|e| *e),
                    "send certificate2"
                );
                let me = self.own_key(cert2.epoch()).clone();
                self.broadcast_in(
                    self.slot_for(view),
                    ConsensusMessage::Certificate2(cert2, me),
                    "broadcast certificate2",
                )?
            },
            ConsensusOutput::SendCertificateHint(id) => {
                debug!(%node, view = %id.view, epoch = %id.epoch, "send certificate hint");
                self.broadcast_in(
                    self.slot_for(id.view),
                    MessageType::CertificateFetch(CertificateFetchMessage::Hint(id)),
                    "broadcast certificate hint",
                )?
            },
            ConsensusOutput::ProposalValidated { proposal, sender } => {
                debug!(
                    %node,
                    view = %proposal.data.view_number,
                    sender = %KeyPrefix::from(&sender),
                    "proposal validated"
                );
            },
            ConsensusOutput::ViewChanged(view, epoch) => {
                let current_view = self.consensus.current_view();
                if view < current_view {
                    warn!(
                        %node, %view, %epoch, %current_view,
                        "ignoring view change to stale view"
                    );
                    return Ok(());
                }
                info!(%node, %view, %epoch, "view changed");
                self.timer.reset_with(view);
                self.gc(epoch, GcScope::Local(view))?;
                let resend = self.block_builder.on_view_changed(view);
                self.participation.on_view_changed(epoch);
                self.on_view_changed_metrics(view, epoch);
                if let Some(resend) = resend {
                    self.send_transactions(resend, epoch)?;
                }

                // Proactively fetch the DRB for the next epoch so
                // late-starting nodes have it before they need it
                let next_epoch = epoch + 1;
                if next_epoch > EpochNumber::genesis() + 1 {
                    self.epoch_manager.request_drb_result(next_epoch);
                }

                if self.leader(view, epoch).as_ref()
                    == Some(self.consensus.signer().id(Some(epoch)))
                    && let Some(upgrade_proposal) = self.upgrade_protocol.maybe_propose(view, epoch)
                {
                    self.broadcast_in(
                        self.slot_for(view),
                        ConsensusMessage::UpgradeProposal(upgrade_proposal),
                        "broadcast upgrade proposal",
                    )?;
                }
            },
            ConsensusOutput::ViewTimedOut(view) => {
                debug!(%node, %view, "view timed out");
                self.server.view_timed_out(view);
                let epoch = self.consensus.current_epoch();
                self.gc(epoch, GcScope::Timeout(view))?;
            },
            ConsensusOutput::ProposalCertified(proposal) => {
                // Without this node's own share nothing pairs, so pin the
                // view here instead: the voters' broadcast shares are held
                // until a commitment admits them, and the header carries it.
                debug!(
                    %node, view = %proposal.view_number,
                    "pinning reconstructor from certified proposal"
                );
                self.notify_vid_reconstructor(&proposal, PinnedBy::Certificate);
            },
            ConsensusOutput::BlockPayloadReconstructed { .. } => {},
            ConsensusOutput::UpgradeDecided(cert) => {
                info!(
                    %node,
                    view = %cert.view_number(),
                    new_version = %cert.data.new_version,
                    first_view = %cert.data.new_version_first_view,
                    "persisting decided upgrade certificate"
                );
                self.storage.update_decided_upgrade_certificate(cert);
            },
        }
        Ok(())
    }

    pub fn node_id(&self) -> &KeyPrefix {
        &self.node_id
    }

    pub fn outbox(&self) -> &Outbox<ConsensusOutput<T>> {
        &self.outbox
    }

    pub fn outbox_mut(&mut self) -> &mut Outbox<ConsensusOutput<T>> {
        &mut self.outbox
    }

    pub fn current_view(&self) -> ViewNumber {
        self.consensus.current_view()
    }

    pub fn last_decided_leaf(&self) -> &Leaf2<T> {
        self.consensus.last_decided_leaf()
    }

    pub fn state(&self, v: ViewNumber) -> Option<&StateEntry<T>> {
        self.state_manager.get_state(v)
    }

    pub fn client_api(&self) -> &ClientApi<T> {
        self.client.handle()
    }

    #[cfg(test)]
    pub(crate) fn consensus(&self) -> &Consensus<T> {
        &self.consensus
    }

    #[cfg(test)]
    pub(crate) fn consensus_mut(&mut self) -> &mut Consensus<T> {
        &mut self.consensus
    }

    #[cfg(test)]
    pub(crate) fn holds_built_dispersal(
        &self,
        view: ViewNumber,
        epoch: EpochNumber,
        commit: VidCommitment2,
    ) -> bool {
        self.built_dispersals.contains_key(&(view, epoch, commit))
    }

    /// What a fetch of the certificate of `kind` at `view` of `epoch` is told.
    #[cfg(test)]
    pub(crate) fn wanted_for_fetch(
        &self,
        kind: CertificateKind,
        view: ViewNumber,
        epoch: EpochNumber,
    ) -> Wanted {
        wanted_for_fetch(&self.consensus, &self.cert_verifiers, kind, view, epoch)
    }

    #[cfg(test)]
    pub(crate) fn block_builder_mut(&mut self) -> &mut BlockBuilder<T> {
        &mut self.block_builder
    }

    #[cfg(test)]
    pub(crate) fn network(&self) -> &Cliquenet<T> {
        &self.network
    }

    #[cfg(test)]
    pub(crate) fn network_mut(&mut self) -> &mut Cliquenet<T> {
        &mut self.network
    }

    /// Refresh the network's peer window for `epoch`.
    ///
    /// The coordinator does this itself whenever a proposal validates, but
    /// before its event loop is started callers can trigger this explicitly
    /// to keep the network up to date.
    pub fn bump_network_epoch(&mut self, epoch: EpochNumber) {
        if let Err(err) = self
            .network
            .apply_epoch(epoch, &self.membership_coordinator)
        {
            error!(%epoch, %err, "network apply_epoch failed");
        }
    }

    pub(crate) fn on_network_message(&mut self, inbound: Inbound<T>) -> Option<ConsensusInput<T>> {
        let Inbound {
            message,
            source_keys,
        } = inbound;
        let sender = KeyPrefix::from(&message.sender);
        let node = self.node_id;
        match message.message_type {
            MessageType::Consensus(msg) => match msg {
                ConsensusMessage::Proposal(p) => {
                    let view = p.view_number();
                    let epoch = p.proposal.data.epoch;
                    let block = p.proposal.data.block_header.block_number();
                    debug!(%node, %sender, %view, %epoch, %block, "recv proposal");
                    if self.is_epoch_too_far_ahead(Some(epoch)) {
                        warn!(%node, %sender, %view, %epoch, "proposal epoch is too far ahead");
                        return None;
                    }
                    if !self.is_view_too_far_ahead(view)
                        && self.proposal_received_at.is_none_or(|(v, _)| v < view)
                    {
                        self.proposal_received_at = Some((view, Instant::now()));
                    }
                    if self.consensus.wants_proposal_for_view(&view, epoch) {
                        self.proposal_validator.validate(p);
                    }
                    None
                },
                ConsensusMessage::VidShareFragment(fragment) => {
                    let view = fragment.data.view_number();
                    debug!(%node, %sender, %view, "received vid share fragment");
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "vid share fragment is too far ahead");
                        return None;
                    }
                    if fragment.data.recipient_key
                        != *self.consensus.signer().id(fragment.data.target_epoch)
                    {
                        warn!(
                            %node,
                            %sender,
                            %view,
                            "ignoring vid share fragment not addressed to this node"
                        );
                        return None;
                    }
                    let Some(epoch) = fragment.data.epoch else {
                        warn!(%node, %sender, %view, "ignoring vid share fragment without an epoch");
                        return None;
                    };
                    if !self.is_fragment_epoch_admissible(epoch) {
                        warn!(
                            %node,
                            %sender,
                            %view,
                            %epoch,
                            "vid share fragment epoch is outside the admissible window"
                        );
                        return None;
                    }
                    if self.leader(view, epoch).as_ref() != Some(&message.sender) {
                        warn!(
                            %node,
                            %sender,
                            %view,
                            %epoch,
                            "ignoring vid share fragment not from the view leader"
                        );
                        return None;
                    }
                    if self.consensus.wants_proposal_for_view(&view, epoch) {
                        let signature = fragment.signature.clone();
                        match self
                            .vid_fragment_accumulator
                            .accept(&message.sender, fragment.data)
                        {
                            Ok(Some(share)) => self
                                .share_validator
                                .validate(SignedProposal::new(share, signature)),
                            Ok(None) => {}, // Still missing some fragments.
                            Err(err) => {
                                warn!(
                                    %node,
                                    %sender,
                                    %view,
                                    %err, "rejecting malformed vid share fragment"
                                );
                            },
                        }
                    }
                    None
                },
                ConsensusMessage::Vote1(vote1) => {
                    let view = vote1.vote.view_number();
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "vote1 is too far ahead");
                        return None;
                    }
                    if !self.is_vote_epoch_admissible(vote1.vote.epoch()) {
                        warn!(
                            %node,
                            %sender,
                            %view,
                            epoch = ?vote1.vote.epoch(),
                            "vote1 epoch is out of range"
                        );
                        return None;
                    }
                    if vote1.vote.signing_key() != message.sender {
                        warn!(%node, %sender, %view, "vote1 signing key != sender");
                        return None;
                    }
                    if !vote1.vote.data.is_well_formed(self.consensus.epoch_length) {
                        warn!(%node, %sender, %view, "vote1 is not well formed");
                        return None;
                    }
                    crate::trace_leader_event!(
                        self.consensus.tracer,
                        view,
                        crate::leader_trace::LeaderEvent::Vote1VMinus1Arrived
                    );
                    let bn = vote1.vote.data.block_number.unwrap_or(0);
                    let epoch_length = self.consensus.epoch_length;
                    let is_epoch_root_vote = epoch_length.position(bn).is_root();
                    debug!(
                        %node, %sender, %view,
                        epoch_root = is_epoch_root_vote,
                        has_state_vote = vote1.state_vote.is_some(),
                        "recv vote1"
                    );
                    let waits_for = if is_epoch_root_vote {
                        // An epoch-root Vote1 MUST carry a state_vote.
                        // Reject otherwise.
                        vote1.state_vote.as_ref()?;
                        self.epoch_root_collector.accumulate_vote(vote1)
                    } else {
                        self.vote1_collector.accumulate_vote(vote1.vote)
                    };
                    // The request is what reports the committee's arrival, on
                    // which the held votes are counted. No relayed certificate
                    // of an SLH-DSA epoch arrives to make it instead.
                    if let Some(epoch) = waits_for {
                        debug!(%node, %sender, %view, %epoch, "vote1 waits for a committee");
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::VidShareBroadcast(share) => {
                    let view = share.view_number();
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "vid share broadcast is too far ahead");
                        return None;
                    }
                    debug!(%node, %sender, %view, "recv vid share broadcast");
                    // The share belongs to the sender (`recipient_key == sender`,
                    // enforced by `handle_vid_share`); it is verified lazily
                    // against the pinned commitment at reconstruction time.
                    self.vid_reconstructor
                        .handle_vid_share(message.sender.clone(), share);
                    None
                },
                ConsensusMessage::Vote2(vote2) => {
                    let view = vote2.view_number();
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "vote2 is too far ahead");
                        return None;
                    }
                    if !self.is_vote_epoch_admissible(vote2.epoch()) {
                        warn!(
                            %node,
                            %sender,
                            %view,
                            epoch = ?vote2.epoch(),
                            "vote2 epoch is out of range"
                        );
                        return None;
                    }
                    if vote2.signing_key() != message.sender {
                        warn!(%node, %sender, %view, "vote2 signing key != sender");
                        return None;
                    }
                    if !vote2.data.is_well_formed(self.consensus.epoch_length) {
                        warn!(%node, %sender, %view, "vote2 is not well formed");
                        return None;
                    }
                    debug!(%node, %sender, %view, "recv vote2");
                    if let Some(epoch) = self.vote2_collector.accumulate_vote(vote2) {
                        debug!(%node, %sender, %view, %epoch, "vote2 waits for a committee");
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::Certificate1(certificate1, _key) => {
                    let view = certificate1.view_number();
                    debug!(
                        %node, %sender, %view,
                        epoch = ?certificate1.epoch().map(|e| *e),
                        "recv certificate1"
                    );
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "certificate1 is too far ahead");
                        return None;
                    }
                    if self.is_epoch_too_far_ahead(certificate1.epoch()) {
                        warn!(%node, %sender, %view, "certificate1 epoch is too far ahead");
                        return None;
                    }
                    if view == ViewNumber::genesis() {
                        warn!(%node, %sender, "certificate1 at the genesis view");
                        return None;
                    }
                    if let Some(epoch) = self
                        .cert_verifiers
                        .cert1
                        .verify(message.sender, certificate1)
                    {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::Certificate2(certificate2, _key) => {
                    let view = certificate2.view_number();
                    debug!(
                        %node, %sender, %view,
                        epoch = ?certificate2.epoch().map(|e| *e),
                        "recv certificate2"
                    );
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "certificate2 is too far ahead");
                        return None;
                    }
                    if self.is_epoch_too_far_ahead(certificate2.epoch()) {
                        warn!(%node, %sender, %view, "certificate2 epoch is too far ahead");
                        return None;
                    }
                    if let Some(epoch) = self
                        .cert_verifiers
                        .cert2
                        .verify(message.sender, certificate2)
                    {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::TimeoutVote(timeout_msg) => {
                    self.on_timeout_vote(
                        &message.sender,
                        TimeoutVote::V2(timeout_msg.vote),
                        timeout_msg.evidence,
                    );
                    None
                },
                ConsensusMessage::TimeoutVote3(timeout_msg) => {
                    match timeout_msg.ballot() {
                        Ok(ballot) => self.on_timeout_vote(
                            &message.sender,
                            TimeoutVote::V3(ballot),
                            timeout_msg.evidence(),
                        ),
                        Err(reason) => warn!(
                            %node, %sender, view = %timeout_msg.view, %reason,
                            "malformed timeout vote"
                        ),
                    }
                    None
                },
                ConsensusMessage::ReVote(revote) => {
                    let view = revote.view_number();
                    let epoch = revote.revote.epoch;
                    debug!(%node, %sender, %view, %epoch, "recv re-vote request");
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "re-vote is too far ahead");
                        return None;
                    }
                    if !self.is_vote_epoch_admissible(Some(epoch)) {
                        warn!(%node, %sender, %view, %epoch, "re-vote epoch is out of range");
                        return None;
                    }
                    // Checked before the lock's epoch can start a catchup.
                    if let Err(err) = revote.revote.well_formed(self.consensus.epoch_length) {
                        warn!(%node, %sender, %view, %err, "malformed re-vote request");
                        return None;
                    }
                    if let Some(epoch) = self.cert_verifiers.revote.verify(message.sender, revote) {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::TimeoutCertificate(tc) => {
                    debug!(
                        %node, %sender,
                        view = %tc.view_number(),
                        epoch = ?tc.data.epoch.map(|e| *e),
                        "recv timeout certificate"
                    );
                    if let Some(epoch) = self.verify_timeout_cert(&message.sender, tc) {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::TimeoutCertificate3(tc) => {
                    debug!(
                        %node, %sender,
                        view = %tc.view_number(),
                        epoch = %tc.epoch,
                        "recv timeout certificate"
                    );
                    if let Some(epoch) = self.verify_timeout_cert3(&message.sender, tc) {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::HighQc(qc) => {
                    debug!(
                        %node, %sender,
                        view = %qc.view_number(),
                        epoch = ?qc.epoch().map(|e| *e),
                        "recv high qc"
                    );
                    if let Some(epoch) = self.verify_advance(&message.sender, qc) {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::EpochChange(epoch_change) => {
                    let view = epoch_change.cert1.view_number();
                    let epoch = epoch_change.cert1.epoch();
                    debug!(%node, %sender, %view, epoch = ?epoch.map(|e| *e), "recv epoch change");
                    if !epoch
                        .is_some_and(|e| is_epoch_admissible(e, self.consensus.current_epoch()))
                    {
                        warn!(%node, %sender, %view, ?epoch, "epoch change is out of range");
                        return None;
                    }
                    if let Some(epoch) = self
                        .cert_verifiers
                        .epoch_change
                        .verify(message.sender, epoch_change)
                    {
                        self.epoch_manager.request_drb_result(epoch);
                    }
                    None
                },
                ConsensusMessage::UpgradeProposal(upgrade_proposal) => {
                    let view = upgrade_proposal.data.view_number();
                    debug!(%node, %sender, %view, "recv upgrade proposal");
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "upgrade proposal is too far ahead");
                        return None;
                    }
                    let current_view = self.consensus.current_view();
                    let current_epoch = self.consensus.current_epoch();
                    let leader = self.leader(view, current_epoch);
                    if let Some(vote) = self.upgrade_protocol.maybe_vote(
                        &upgrade_proposal,
                        &message.sender,
                        leader.as_ref(),
                        current_view,
                        current_epoch,
                    ) && let Err(err) = self.broadcast_in(
                        self.slot_for(view),
                        ConsensusMessage::UpgradeVote(vote),
                        "upgrade vote",
                    ) {
                        warn!(%node, %err, "network error while broadcasting upgrade vote");
                    }
                    None
                },
                ConsensusMessage::UpgradeVote(vote) => {
                    let view = vote.view_number();
                    if self.is_view_too_far_ahead(view) {
                        warn!(%node, %sender, %view, "upgrade vote is too far ahead");
                        return None;
                    }
                    if !self.is_vote_epoch_admissible(vote.epoch()) {
                        warn!(
                            %node,
                            %sender,
                            %view,
                            epoch = ?vote.epoch(),
                            "upgrade vote epoch is out of range"
                        );
                        return None;
                    }
                    if vote.signing_key() != message.sender {
                        warn!(%node, %sender, %view, "upgrade vote signing key != sender");
                        return None;
                    }
                    debug!(%node, %sender, %view, "recv upgrade vote");
                    self.upgrade_vote_collector.accumulate_vote(vote);
                    None
                },
            },
            MessageType::Block(msg) => {
                match msg {
                    BlockMessage::Transactions(msg) => {
                        debug!(
                            %node, %sender,
                            view = %msg.view,
                            count = msg.transactions.len(),
                            "recv transactions"
                        );
                        if !self.is_view_too_far_ahead(msg.view) {
                            self.block_builder.on_transactions(msg)
                        }
                    },
                    BlockMessage::DedupManifest(manifest) => {
                        debug!(
                            %node, %sender,
                            view = %manifest.view,
                            epoch = %manifest.epoch,
                            hashes = manifest.hashes.len(),
                            "recv dedup manifest"
                        );
                        if !self.is_view_too_far_ahead(manifest.view)
                            && let Some(view_leader) = self.leader(manifest.view, manifest.epoch)
                            && view_leader == message.sender
                        {
                            self.block_builder.on_dedup_manifest(manifest)
                        }
                    },
                }
                None
            },
            MessageType::ProposalFetch(ProposalFetchMessage::Request(request)) => {
                let view = request.view_number();
                let source = KeyPrefixes(&source_keys);
                debug!(%node, %source, %view, "recv proposal fetch request");
                let requester = &request.payload.key;
                if !source_keys.contains(requester) {
                    warn!(
                        %node,
                        %source,
                        requester = %KeyPrefix::from(requester),
                        %view,
                        "ignoring proposal fetch request for a key its sender does not hold"
                    );
                    return None;
                }
                if !request.validate_from(&source_keys) {
                    warn!(
                        %node,
                        requester = %KeyPrefix::from(requester),
                        %view,
                        "ignoring invalid proposal fetch request signature"
                    );
                    return None;
                }
                let proposals: Vec<_> = self
                    .consensus
                    .signed_proposals_for_fetch(&view)
                    .into_iter()
                    .cloned()
                    .collect();
                for proposal in proposals {
                    if let Err(err) = self.unicast_in(
                        self.slot_for(view),
                        requester,
                        MessageType::ProposalFetch(ProposalFetchMessage::Response(Box::new(
                            proposal,
                        ))),
                        "proposal response",
                    ) {
                        warn!(%node, %err, "network error while sending proposal response");
                    }
                }
                None
            },
            MessageType::ProposalFetch(ProposalFetchMessage::Response(proposal)) => {
                debug!(
                    %node,
                    source = %KeyPrefixes(&source_keys),
                    view = %proposal.data.view_number,
                    "recv proposal fetch response"
                );
                self.pending_proposal_fetches.resolve(&proposal);
                self.maybe_validate_fetched_proposal(*proposal);
                None
            },
            MessageType::PayloadFetch(PayloadFetchMessage::Req(request)) => {
                let view = request.view_number();
                debug!(%node, %sender, %view, "received payload fetch request");
                let epoch = self
                    .consensus
                    .proposal_at(view)
                    .map_or_else(|| self.consensus.current_epoch(), |p| p.epoch);
                if let Err(err) = self.server.handle_request(
                    &request,
                    &message.sender,
                    self.consensus.current_view(),
                    epoch,
                    self.network.sender(),
                ) {
                    warn!(%node, %sender, %view, %err, "failed to send payload response");
                }
                None
            },
            MessageType::PayloadFetch(PayloadFetchMessage::Res(response)) => {
                let view = response.view_number();
                debug!(%node, %sender, %view, "received payload fetch response");
                let refused = self.fetcher.response(
                    response,
                    &message.sender,
                    &self.consensus,
                    &self.membership_coordinator,
                );
                for commit in refused {
                    if !self.consensus.is_reconstructed(view, commit)
                        && let Some((peer, request)) = self.fetcher.request(
                            view,
                            commit,
                            Retry::SameRound,
                            &self.consensus,
                            &self.membership_coordinator,
                        )
                        && let Err(err) =
                            self.unicast_in(self.slot_for(view), &peer, request, "payload request")
                    {
                        warn!(%node, %sender, %view, %err, "failed to send payload request");
                    }
                }
                None
            },
            MessageType::CertificateFetch(fetch) => {
                match fetch {
                    CertificateFetchMessage::Hint(id) => {
                        self.on_certificate_hint(message.sender, id)
                    },
                    CertificateFetchMessage::Request(id) => {
                        self.on_certificate_request(&message.sender, id)
                    },
                    CertificateFetchMessage::Response(certificate) => {
                        self.on_certificate_response(message.sender, certificate)
                    },
                }
                None
            },
            MessageType::External(data) => {
                debug!(
                    %node,
                    source = %KeyPrefixes(&source_keys),
                    bytes = data.len(),
                    "recv external message"
                );
                let _ = self.external_tx.send(OpaqueMessage { source_keys, data });
                None
            },
        }
    }

    /// Note the peer that says it holds a certificate this node lacks, to ask
    /// it once the node's own votes had the time to produce the certificate.
    fn on_certificate_hint(&mut self, announcer: T::SignatureKey, id: CertificateId<T>) {
        let node = self.node_id;
        let peer = KeyPrefix::from(&announcer);
        let (view, epoch) = (id.view, id.epoch);
        debug!(%node, %peer, %view, %epoch, "recv certificate hint");
        if !self.admits_certificate(&id) {
            warn!(%node, %peer, %view, %epoch, "certificate hint is out of range");
            return;
        }
        if wants_certificate(&self.consensus, id.kind, view, epoch) {
            self.cert_fetcher
                .hint(id, announcer, tokio::time::Instant::now());
        }
    }

    /// Ask for the announced certificates this node still lacks.
    fn request_certificates(&mut self) {
        let node = self.node_id;
        let (consensus, verifiers) = (&self.consensus, &self.cert_verifiers);
        let requests = self
            .cert_fetcher
            .requests(tokio::time::Instant::now(), |kind, view, epoch| {
                wanted_for_fetch(consensus, verifiers, kind, view, epoch)
            });
        for (peer, id) in requests {
            let view = id.view;
            debug!(%node, peer = %KeyPrefix::from(&peer), %view, "send certificate request");
            if let Err(err) = self.unicast_in(
                self.slot_for(view),
                &peer,
                MessageType::CertificateFetch(CertificateFetchMessage::Request(id)),
                "certificate request",
            ) {
                warn!(%node, %view, %err, "failed to send certificate request");
            }
        }
    }

    /// Verify a certificate this node asked `sender` for, as it verifies a
    /// relayed one. A response it did not ask for is dropped.
    fn on_certificate_response(
        &mut self,
        sender: T::SignatureKey,
        certificate: FetchedCertificate<T>,
    ) {
        let node = self.node_id;
        let peer = KeyPrefix::from(&sender);
        let id = certificate.id();
        debug!(%node, %peer, view = %id.view, epoch = %id.epoch, "recv certificate response");
        if !self.cert_fetcher.response(&id, &sender) {
            warn!(%node, %peer, view = %id.view, "certificate response nobody asked for");
            return;
        }
        let missing_epoch = match certificate {
            // With it alone this node could lock on the root but not propose
            // on it. It counts as a wrong answer: at the peer's deadline the
            // fetch asks the other announcers.
            FetchedCertificate::Certificate1(cert1)
                if certifies_epoch_root(&cert1, self.consensus.epoch_length) =>
            {
                warn!(%node, %peer, view = %id.view, "epoch root certificate1 without its state certificate");
                return;
            },
            FetchedCertificate::Certificate1(cert1) => {
                self.cert_verifiers.cert1.verify(sender, cert1)
            },
            FetchedCertificate::Certificate2(cert2) => {
                self.cert_verifiers.cert2.verify(sender, cert2)
            },
            FetchedCertificate::EpochRootCertificate1(root) => {
                self.cert_verifiers.epoch_root.verify(sender, *root)
            },
        };
        if let Some(epoch) = missing_epoch {
            self.epoch_manager.request_drb_result(epoch);
        }
    }

    /// Send `requester` the certificate it asks for, if this node holds it.
    fn on_certificate_request(&mut self, requester: &T::SignatureKey, id: CertificateId<T>) {
        let node = self.node_id;
        let peer = KeyPrefix::from(requester);
        let (view, epoch) = (id.view, id.epoch);
        debug!(%node, %peer, %view, %epoch, "recv certificate request");
        if !self.admits_certificate(&id) {
            warn!(%node, %peer, %view, %epoch, "certificate request is out of range");
            return;
        }
        let Some(certificate) = self.cert_server.response(&id, requester, &self.consensus) else {
            debug!(%node, %peer, %view, %epoch, "no certificate to answer the request with");
            return;
        };
        if let Err(err) = self.unicast_in(
            self.slot_for(view),
            requester,
            MessageType::CertificateFetch(CertificateFetchMessage::Response(certificate)),
            "certificate response",
        ) {
            warn!(%node, %peer, %view, %err, "failed to send certificate response");
        }
    }

    fn on_state_manager_output(
        &mut self,
        output: StateManagerOutput<T>,
    ) -> Option<ConsensusInput<T>> {
        match output {
            StateManagerOutput::State {
                response,
                validated: true,
            } => Some(ConsensusInput::StateValidated(response)),
            StateManagerOutput::State {
                response,
                validated: false,
            } => Some(ConsensusInput::StateValidationFailed(response)),
            StateManagerOutput::Header {
                response,
                header: Some(hdr),
            } => Some(ConsensusInput::HeaderCreated(
                response.view,
                proposal_commitment(&response.parent_proposal),
                hdr,
            )),
            StateManagerOutput::Header {
                response,
                header: None,
            } => {
                warn!(view = %response.view, "header creation failed");
                None
            },
        }
    }

    /// The slot for a message about `view`.
    ///
    /// A node can send a message about a later view than its own: it enters a view only after
    /// rebuilding the parent block. Every view change drops queued messages more than one slot
    /// below the new view, so such a message takes its own view to survive the view changes the
    /// node still has to make. A message about an earlier view takes the current view, which is
    /// never below that bound.
    fn slot_for(&self, view: ViewNumber) -> ViewNumber {
        view.max(self.consensus.current_view())
    }

    fn broadcast_in(
        &self,
        slot: ViewNumber,
        message_type: impl Into<MessageType<T, Validated>>,
        ctx: &'static str,
    ) -> Result<(), CoordinatorError> {
        let message = self.own_message(message_type.into());
        self.network
            .sender()
            .broadcast(slot, &message)
            .map_err(|e| CoordinatorError::from(e).context(ctx))
    }

    fn unicast_in(
        &self,
        slot: ViewNumber,
        recipient: &T::SignatureKey,
        message_type: impl Into<MessageType<T, Validated>>,
        ctx: &'static str,
    ) -> Result<(), CoordinatorError> {
        let message = self.own_message(message_type.into());
        self.network
            .sender()
            .unicast(slot, recipient, &message)
            .map_err(|e| CoordinatorError::from(e).context(ctx))
    }

    /// `message_type` as a message from this node, sent under [`Self::own_key`].
    fn own_message(&self, message_type: MessageType<T, Validated>) -> Message<T, Validated> {
        Message {
            sender: self.own_key(message_type.epoch()).clone(),
            message_type,
        }
    }

    /// This node's key in a message of `epoch`, or of the current epoch for a
    /// message that names none.
    fn own_key(&self, epoch: Option<EpochNumber>) -> &T::SignatureKey {
        let epoch = epoch.unwrap_or_else(|| self.consensus.current_epoch());
        self.consensus.signer().id(Some(epoch))
    }

    /// Sends `forward` to the leaders of the `fanout` views from its own, each leader once with
    /// the earliest of its views.
    fn send_transactions(
        &mut self,
        forward: TransactionMessage<T>,
        epoch: EpochNumber,
    ) -> Result<(), CoordinatorError> {
        let leaders = self.upcoming_leaders(forward.view, self.block_builder.fanout().get(), epoch);
        for (view, leader) in leaders {
            let message = TransactionMessage {
                view,
                transactions: forward.transactions.clone(),
            };
            self.unicast_in(
                self.slot_for(view),
                &leader,
                MessageType::Block(BlockMessage::Transactions(message)),
                "unicast transactions",
            )?;
        }
        Ok(())
    }

    /// The leaders of the `count` views from `first`, each once with the earliest of its views.
    fn upcoming_leaders(
        &mut self,
        first: ViewNumber,
        count: u64,
        epoch: EpochNumber,
    ) -> Vec<(ViewNumber, T::SignatureKey)> {
        let mut leaders = Vec::<(ViewNumber, T::SignatureKey)>::new();
        for view in (0..count).map(|ahead| first + ahead) {
            let Some(leader) = self.upcoming_leader(view, epoch) else {
                warn!(%view, %epoch, "failed to resolve an upcoming leader");
                continue;
            };
            if leaders.iter().all(|(_, known)| *known != leader) {
                leaders.push((view, leader));
            }
        }
        leaders
    }

    /// The leader of an upcoming `view`. Consensus picks it with the epoch of the block it
    /// proposes, which is the next epoch when that block builds on its epoch's last block. Timed
    /// out views add no block, so the latest proposal is the best guess for that parent. `epoch`
    /// is the fallback when there is no proposal yet or its epoch's stake table is unknown.
    fn upcoming_leader(&mut self, view: ViewNumber, epoch: EpochNumber) -> Option<T::SignatureKey> {
        let expected = self.consensus.last_proposal_before(view).map(|p| {
            if self
                .consensus
                .epoch_length
                .position(p.block_header.block_number())
                .is_last()
            {
                p.epoch + 1
            } else {
                p.epoch
            }
        });
        expected
            .and_then(|e| self.leader(view, e))
            .or_else(|| self.leader(view, epoch))
    }

    fn leader(&mut self, view: ViewNumber, epoch: EpochNumber) -> Option<T::SignatureKey> {
        let membership = self
            .membership_coordinator
            .membership_for_epoch(epoch)
            .ok()?;
        membership.leader(view).ok()
    }

    fn on_client_request(&mut self, request: ClientRequest<T>) -> Result<(), CoordinatorError> {
        match request {
            ClientRequest::CurrentView(tx) => {
                let _ = tx.send(self.consensus.current_view());
            },
            ClientRequest::CurrentEpoch(tx) => {
                let _ = tx.send(self.consensus.current_epoch());
            },
            ClientRequest::DecidedLeaf(tx) => {
                let _ = tx.send(self.consensus.last_decided_leaf().clone());
            },
            ClientRequest::DecidedState(tx) => {
                let view = self.consensus.last_decided_leaf().view_number();
                let _ = tx.send(self.state(view).map(|s| s.state.clone()));
            },
            ClientRequest::UndecidedLeaves(tx) => {
                let _ = tx.send(self.consensus.undecided_leaves().cloned().collect());
            },
            ClientRequest::GetState { view, respond } => {
                let _ = respond.send(self.state(view).map(|s| s.state.clone()));
            },
            ClientRequest::GetStateAndDelta { view, respond } => {
                let _ = respond.send(match self.state(view) {
                    Some(s) => (Some(s.state.clone()), s.delta.clone()),
                    None => (None, None),
                });
            },
            ClientRequest::ProposalParticipation { epoch, respond } => {
                let _ = respond.send(match epoch {
                    Some(epoch) => self.participation.proposal_participation(epoch),
                    None => self.participation.current_proposal_participation(),
                });
            },
            ClientRequest::VoteParticipation { epoch, respond } => {
                let _ = respond.send(match epoch {
                    Some(epoch) => self.participation.vote_participation(epoch),
                    None => self.participation.current_vote_participation(),
                });
            },
            ClientRequest::SubmitTransaction { tx, respond } => {
                let forward = match self.block_builder.on_submit_transaction(tx) {
                    Ok(forward) => forward,
                    Err(err) => {
                        let _ = respond.send(Err(err));
                        return Ok(());
                    },
                };
                // The transaction is queued, and the retry buffer resends it if no leader
                // resolves now.
                let _ = respond.send(Ok(()));
                if let Some(forward) = forward {
                    self.send_transactions(forward, self.consensus.current_epoch())?;
                }
            },
            ClientRequest::UpdateLeaf { update, respond } => {
                self.state_manager.update_state(update);
                let _ = respond.send(());
            },
            ClientRequest::RequestProposal {
                view,
                leaf_commitment,
                respond,
            } => {
                if let Some(proposal) = self.consensus.signed_proposal(view, leaf_commitment) {
                    let _ = respond.send(Ok(proposal.clone()));
                    return Ok(());
                }
                if !self
                    .pending_proposal_fetches
                    .contains_request(view, leaf_commitment)
                {
                    self.broadcast_proposal_fetch(view)?;
                }
                self.pending_proposal_fetches
                    .push(view, leaf_commitment, respond);
            },
            ClientRequest::SendExternalMessage {
                payload,
                recipient,
                respond,
            } => {
                let message = self.own_message(MessageType::External(payload));
                let result = self
                    .network
                    .sender()
                    .unicast(self.consensus.current_view(), &recipient, &message)
                    .map_err(|err| {
                        CoordinatorError::from(err)
                            .context("send external message")
                            .into()
                    });
                let _ = respond.send(result);
            },
        }

        Ok(())
    }

    fn record_voted_view(&mut self, view: ViewNumber) {
        if self.voted_view.is_some_and(|v| v >= view) {
            return;
        }
        self.voted_view = Some(view);
        if let Some(m) = &self.metrics {
            m.consensus.last_voted_view.set(*view as usize);
        }
    }

    fn on_view_changed_metrics(&mut self, view: ViewNumber, epoch: EpochNumber) {
        if let Some((started_view, started_epoch, started_at)) = self.view_started
            && started_view == view
        {
            if epoch > started_epoch {
                self.view_started = Some((view, epoch, started_at));
            }
            return;
        }
        let prev = self.view_started.replace((view, epoch, Instant::now()));
        let duration_as_leader = prev.and_then(|(prev_view, prev_epoch, entered)| {
            (self.leader(prev_view, prev_epoch).as_ref()
                == Some(self.consensus.signer().id(Some(prev_epoch))))
            .then(|| entered.elapsed())
        });
        let Some(m) = &self.metrics else { return };
        let consensus = &m.consensus;
        consensus.current_view.set(*view as usize);
        let invalid_certs = self
            .cert_verifiers
            .num_invalid_certs()
            .saturating_sub(self.invalid_certs_at_decide);
        consensus.invalid_qc.set(invalid_certs as usize);
        let last_decided_view = self.consensus.last_decided_view();
        if view > last_decided_view {
            consensus
                .number_of_views_since_last_decide
                .set((*view - *last_decided_view) as usize);
        }
        if let Some(duration) = duration_as_leader {
            consensus
                .view_duration_as_leader
                .add_point(duration.as_secs_f64());
        }
        let (outstanding_txns, outstanding_bytes) = self.block_builder.outstanding_transactions();
        consensus.outstanding_transactions.set(outstanding_txns);
        consensus
            .outstanding_transactions_memory_size
            .set(outstanding_bytes);
    }

    fn on_decide_metrics(&mut self, leaves: &[Leaf2<T>]) {
        let Some(newest) = leaves.first() else { return };
        // The consensus watermark already includes this batch, so the batch
        // advanced the decide frontier iff its newest view is the watermark;
        // a gap-fill decide of older views must not regress the gauges.
        let advanced = newest.view_number() == self.consensus.last_decided_view();
        if advanced {
            self.invalid_certs_at_decide = self.cert_verifiers.num_invalid_certs();
        }
        let Some(m) = &self.metrics else { return };
        let consensus = &m.consensus;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        for leaf in leaves {
            let txn_bytes = self
                .payload_txn_bytes
                .get(&leaf.view_number())
                .copied()
                .or_else(|| leaf.block_payload_ref().map(|p| p.txn_bytes()));
            if let Some(txn_bytes) = txn_bytes {
                consensus.finalized_bytes.add_point(txn_bytes as f64);
            }
            if advanced {
                match (now as u64).checked_sub(leaf.block_header().timestamp()) {
                    Some(age) => consensus.proposal_to_decide_time.add_point(age as f64),
                    None => error!(
                        timestamp = leaf.block_header().timestamp(),
                        "failed to calculate proposal to decide time: timestamp in the future"
                    ),
                }
            }
        }
        if !advanced {
            return;
        }
        consensus.last_decided_time.set(now as usize);
        consensus.invalid_qc.set(0);
        consensus
            .last_decided_view
            .set(*newest.view_number() as usize);
        consensus
            .last_synced_block_height
            .set(newest.block_header().block_number() as usize);
        if let Some(views_in_flight) =
            (*self.consensus.current_view()).checked_sub(*newest.view_number())
        {
            consensus
                .number_of_views_per_decide_event
                .add_point(views_in_flight as f64);
        }
    }

    /// Broadcast a signed proposal fetch request for `view` to all peers.
    fn broadcast_proposal_fetch(&mut self, view: ViewNumber) -> Result<(), CoordinatorError> {
        let request = self
            .consensus
            .signed_proposal_fetch_request(view)
            .map_err(|err| {
                let err = format!("failed to sign proposal request: {err}");
                CoordinatorError::regular(err).context("sign proposal request")
            })?;
        self.broadcast_in(
            self.slot_for(view),
            MessageType::ProposalFetch(ProposalFetchMessage::Request(request)),
            "broadcast proposal request",
        )
    }

    fn request_missing_proposal(
        &mut self,
        view: ViewNumber,
        leaf_commit: Commitment<Leaf2<T>>,
    ) -> Result<(), CoordinatorError> {
        // Asked again once the view has moved on: nothing may have been able
        // to answer, and while a boundary is stuck nothing is decided that
        // would clear the request.
        let current = self.consensus.current_view();
        let key = ProposalFetchKey::new(view, leaf_commit);
        if self
            .requested_missing_proposals
            .get(&key)
            .is_some_and(|asked_in| *asked_in >= current)
        {
            return Ok(());
        }
        self.requested_missing_proposals.insert(key, current);
        self.broadcast_proposal_fetch(view)
    }

    fn maybe_validate_fetched_proposal(&mut self, proposal: SignedProposal<T, Proposal<T>>) {
        let view = proposal.data.view_number;
        // Matched by leaf: a block fetched by a re-vote certificate's view
        // comes back proposed at an earlier one.
        let leaf_commitment = proposal_commitment(&proposal.data);
        let Some(key) = self
            .requested_missing_proposals
            .keys()
            .find(|key| key.leaf_commitment == leaf_commitment && key.view >= view)
            .copied()
        else {
            return;
        };
        self.requested_missing_proposals.remove(&key);
        if self.consensus.proposals().contains(view, leaf_commitment) {
            return;
        }
        self.proposal_validator
            .validate_fetched(ProposalMessage::unchecked(proposal));
    }

    /// Pin the reconstructor to `proposal`'s payload commitment, so the shares
    /// the voters broadcast for its view can rebuild the payload.
    fn notify_vid_reconstructor(&mut self, proposal: &Proposal<T>, pinned_by: PinnedBy) {
        let view = proposal.view_number;
        let VidCommitment::V2(payload_commitment) = proposal.block_header.payload_commitment()
        else {
            warn!(node = %self.node_id, %view, "proposal payload commitment is not V2");
            return;
        };
        let expected_param = expected_vid_param(&self.membership_coordinator, proposal.epoch);
        self.vid_reconstructor.handle_proposal(
            view,
            payload_commitment,
            proposal.block_header.metadata().clone(),
            proposal.epoch,
            expected_param,
            pinned_by,
        );
    }

    fn gc(&mut self, epoch: EpochNumber, scope: GcScope) -> Result<(), CoordinatorError> {
        self.consensus.gc(scope);
        match scope {
            GcScope::Local(current) => {
                // The previous view is kept: its messages may still arrive, and
                // at an epoch boundary a re-vote's certificate can move this node
                // past the view of the next epoch's first block before it votes
                // on it or, as its leader, proposes it.
                let view = current.saturating_sub(GC_MARGIN_VIEWS.get() - 1).into();
                self.block_builder.gc(view);
                self.vid_disperser.gc(view);
                self.vid_fragment_accumulator.gc(view);
                self.network.gc(view)?;
                self.timeout_collector.gc(view);
                self.timeout_one_honest_collector.gc(view);
                self.timeout3_collector.gc(view);
                self.timeout_one_honest3_collector.gc(view);
                self.vote1_collector.gc(view);
                let floor = self.certificate_floor(current);
                self.vote2_collector.gc(floor + 1);
                self.cert_fetcher.gc(floor);
                self.upgrade_vote_collector.gc(view);
                self.upgrade_protocol.gc(view);
            },
            GcScope::Decided(view) => {
                let decide_floor = self.consensus.decide_floor();
                self.epoch_manager.gc(epoch);
                self.epoch_root_collector.gc(view);
                self.cert_verifiers.gc(decide_floor, epoch);
                self.cert_fetcher.gc(decide_floor);
                self.cert_server.gc(decide_floor);
                self.pending_proposal_fetches.gc(view);
                self.requested_missing_proposals
                    .retain(|key, _| key.view > view);
                self.fetcher.gc(view);
                self.state_manager.gc(view);
                self.storage
                    .gc(view.saturating_sub(STORAGE_GC_MARGIN).into());
                self.vid_reconstructor
                    .gc(view.saturating_sub(VID_RECONSTRUCT_GC_MARGIN).into());
                let vc = VidCommitment2::default();
                self.da_payloads = self.da_payloads.split_off(&(view, vc));
                self.built_dispersals =
                    self.built_dispersals
                        .split_off(&(view, EpochNumber::new(0), vc));
                self.payload_txn_bytes = self.payload_txn_bytes.split_off(&(decide_floor + 1));
            },
            GcScope::Timeout(view) => {
                // The shares voters broadcast for the view before stay until now, so a
                // node a timeout certificate moved past a view before any certificate of
                // it arrived can still rebuild the payload once it fetches the proposal.
                let before = ViewNumber::from(view.saturating_sub(1));
                if !self.consensus.keeps_payload_on_timeout(before) {
                    self.vid_reconstructor.retire_view(before);
                }
                // The same guard keeps `Consensus::gc` from dropping its half.
                if self.consensus.keeps_payload_on_timeout(view) {
                    return Ok(());
                }
                let vc = VidCommitment2::default();
                self.da_payloads
                    .extract_if((view, vc)..(view + 1, vc), |_, _| true)
                    .for_each(drop);
                let e = EpochNumber::new(0);
                self.built_dispersals
                    .extract_if((view, e, vc)..(view + 1, e, vc), |_, _| true)
                    .for_each(drop);
            },
        }
        Ok(())
    }

    /// The latest view whose vote2 tallies and certificate fetches we drop.
    ///
    /// A late certificate can still help decide a block above the decide
    /// floor. When timeouts advance the view without a decision, keep only
    /// the last `DECIDE_BUFFER` views behind ours so that neither tallies
    /// nor records of peers asked for a certificate grow without bound.
    fn certificate_floor(&self, current: ViewNumber) -> ViewNumber {
        self.consensus
            .decide_floor()
            .max(current.saturating_sub(DECIDE_BUFFER + 1).into())
    }

    /// We ignore votes more than `MAX_VIEWS_AHEAD` ahead of ours.
    fn is_view_too_far_ahead(&self, v: ViewNumber) -> bool {
        v > self.consensus.current_view() + *MAX_VIEWS_AHEAD
    }

    /// Is `epoch` close enough to the node's own to tally a vote naming it?
    fn is_vote_epoch_admissible(&self, epoch: Option<EpochNumber>) -> bool {
        let current = self.consensus.current_epoch();
        epoch.is_none_or(|e| is_epoch_admissible(e, current))
    }

    /// We ignore messages more than `EPOCH_CHANGE_LOOKAHEAD` ahead of ours.
    fn is_epoch_too_far_ahead(&self, epoch: Option<EpochNumber>) -> bool {
        let current = self.consensus.current_epoch();
        epoch.is_some_and(|e| e > current + EPOCH_CHANGE_LOOKAHEAD)
    }

    /// We ignore messages more than `EPOCH_CHANGE_LOOKBEHIND` behind ours.
    fn is_epoch_too_far_behind(&self, epoch: EpochNumber) -> bool {
        let current = self.consensus.current_epoch();
        epoch.u64() < current.saturating_sub(EPOCH_CHANGE_LOOKBEHIND)
    }

    /// Whether a certificate fetch message naming `id` is worth acting on: its
    /// view is not too far ahead and its epoch is close enough to the node's own.
    fn admits_certificate(&self, id: &CertificateId<T>) -> bool {
        !self.is_view_too_far_ahead(id.view)
            && is_epoch_admissible(id.epoch, self.consensus.current_epoch())
    }

    /// Is `epoch` close enough to the node's own to buffer a fragment naming it?
    fn is_fragment_epoch_admissible(&self, epoch: EpochNumber) -> bool {
        let current = self.consensus.current_epoch();
        is_epoch_admissible(epoch, current)
    }

    pub(crate) fn catchup_evidence(&self) -> Option<ConsensusMessage<T, Validated>> {
        Some(match self.consensus.catchup_evidence()? {
            CatchupEvidence::Qc(qc) => ConsensusMessage::HighQc(qc),
            CatchupEvidence::Tc(tc) => ConsensusMessage::TimeoutCertificate(tc),
            CatchupEvidence::Tc3(tc) => ConsensusMessage::TimeoutCertificate3(tc),
        })
    }

    fn on_timeout_vote(
        &mut self,
        sender: &T::SignatureKey,
        mut vote: TimeoutVote<T>,
        evidence: Option<CatchupEvidence<T>>,
    ) {
        let node = self.node_id;
        let view = vote.view_number();
        if vote.signing_key() != *sender {
            warn!(%node, %sender, %view, "timeout vote signing key != sender");
            return;
        }

        let current_view = self.consensus.current_view();
        let has_evidence = evidence.is_some();

        if let Some(e) = evidence.filter(|e| e.view_number() >= current_view) {
            let epoch = match e {
                CatchupEvidence::Qc(qc) => self.verify_advance(sender, qc),
                CatchupEvidence::Tc(tc) => self.verify_timeout_cert(sender, tc),
                CatchupEvidence::Tc3(tc) => self.verify_timeout_cert3(sender, tc),
            };
            if let Some(epoch) = epoch {
                self.epoch_manager.request_drb_result(epoch);
            }
        }

        if self.is_view_too_far_ahead(view) {
            warn!(%node, %sender, %view, "timeout vote is too far ahead");
            return;
        }

        if !vote.is_well_formed() {
            warn!(%node, %sender, %view, "timeout vote not well formed");
            return;
        }

        // A vote of an epoch this node has left comes from a node that has not
        // learnt it ended; the epoch change brings it across.
        if vote.binds_epoch()
            && let Some(epoch) = vote.epoch()
            && epoch < self.consensus.current_epoch()
        {
            self.send_epoch_change(sender, epoch);
        }

        if view < current_view {
            debug!(
                %node, %sender, %view, %current_view,
                "timeout vote for stale view; replying with catchup evidence"
            );
            self.send_catchup_evidence(sender, view);
            return;
        }

        debug!(%node, %sender, %view, has_evidence, "recv timeout vote");

        // A vote that does not bind its epoch names no committee: its
        // signature covers only the view, so the epoch field is whatever the
        // sender wrote there. Tallying it under this node's own epoch keeps
        // every such vote for a view in one tally, and leaves the committee it
        // is verified against to this node rather than to whoever sent the
        // first vote. Votes that do bind their epoch are tallied under it.
        //
        // The node's epoch can still move while a view is collecting, which
        // leaves the votes it has taken so far under the epoch it left. They
        // are not merged into the new tally; what recovers them is that a node
        // re-signs and re-sends its timeout vote on every re-arm of the timer,
        // so the new tally fills from the next round.
        if let TimeoutVote::V2(vote) = &mut vote {
            vote.data.epoch = Some(self.consensus.current_epoch());
        }

        if !self.is_vote_epoch_admissible(vote.epoch()) {
            warn!(
                %node,
                %sender,
                %view,
                epoch = ?vote.epoch(),
                "timeout vote epoch is out of range"
            );
            return;
        }

        if vote.binds_epoch() != self.consensus.upgrade_lock().timeout_epoch_bound(view) {
            warn!(%node, %sender, %view, "timeout vote has the wrong form for its version");
            return;
        }

        match vote {
            TimeoutVote::V2(vote) => {
                self.timeout_collector.accumulate_vote(vote.clone());
                self.timeout_one_honest_collector.accumulate_vote(vote);
            },
            TimeoutVote::V3(ballot) => {
                // A vote whose lock is of an epoch whose committee is not
                // known yet waits in the collector (`Ballot::epochs`).
                if let Some(epoch) = self.timeout3_collector.accumulate_vote(ballot.clone()) {
                    debug!(%node, %sender, %view, %epoch, "timeout vote waits for a committee");
                    self.epoch_manager.request_drb_result(epoch);
                }
                self.timeout_one_honest3_collector.accumulate_vote(ballot);
            },
        }
    }

    /// Submit a `Cert1` that would advance our view for verification.
    ///
    /// A certificate at the genesis view passes the verifier unsigned, which is
    /// right only for the genesis QC, so any other one claiming that view is
    /// dropped here. Dropping it before verification rather than in consensus
    /// also keeps it out of the verifier's completed keys, where a forgery
    /// naming the genesis epoch would shadow the genesis QC itself.
    fn verify_advance(
        &mut self,
        sender: &T::SignatureKey,
        qc: Certificate1<T>,
    ) -> Option<EpochNumber> {
        let genesis = ViewNumber::genesis();
        if qc.view_number() == genesis
            && self
                .consensus
                .cert1_at(genesis)
                .is_none_or(|seeded| seeded.data != qc.data)
        {
            warn!(node = %self.node_id, %sender, "cert1 at the genesis view is not the genesis QC");
            return None;
        }
        self.cert_verifiers.advance.verify(sender.clone(), qc)
    }

    fn verify_timeout_cert(
        &mut self,
        sender: &T::SignatureKey,
        tc: TimeoutCertificate2<T>,
    ) -> Option<EpochNumber> {
        let view = tc.view_number();
        if self.consensus.upgrade_lock().timeout_epoch_bound(view) {
            warn!(node = %self.node_id, %sender, %view, "inadmissible timeout certificate");
            return None;
        }
        self.cert_verifiers.timeout.verify(sender.clone(), tc)
    }

    fn verify_timeout_cert3(
        &mut self,
        sender: &T::SignatureKey,
        tc: TimeoutCertificate3<T>,
    ) -> Option<EpochNumber> {
        let view = tc.view_number();
        let epoch = tc.epoch;
        if self.is_epoch_too_far_behind(epoch) {
            warn!(node = %self.node_id, %sender, %view, %epoch, "timeout certificate too far behind");
            return None;
        }
        if !self.consensus.upgrade_lock().timeout_epoch_bound(view) {
            warn!(node = %self.node_id, %sender, %view, "inadmissible timeout certificate");
            return None;
        }
        if view < self.consensus.decide_floor() {
            debug!(node = %self.node_id, %sender, %view, "stale timeout certificate");
            return None;
        }
        if let Err(err) = tc.check_lock() {
            warn!(node = %self.node_id, %sender, %view, %err, "malformed timeout certificate");
            return None;
        }
        self.cert_verifiers.timeout3.verify(sender.clone(), tc)
    }

    fn send_epoch_change(&mut self, peer: &T::SignatureKey, epoch: EpochNumber) {
        let Some(epoch_change) = self.consensus.epoch_change_ending(epoch) else {
            return;
        };
        let message = self.own_message(MessageType::Consensus(ConsensusMessage::EpochChange(
            epoch_change,
        )));
        if let Err(err) =
            self.network
                .sender()
                .unicast(self.consensus.current_view(), peer, &message)
        {
            warn!(%epoch, %err, "failed to send epoch change");
        }
    }

    fn send_catchup_evidence(&mut self, peer: &T::SignatureKey, stale_view: ViewNumber) {
        let Some(evidence) = self.catchup_evidence() else {
            return;
        };
        let view = evidence.view_number();
        if view < stale_view {
            return;
        }
        if let Err(err) = self.unicast_in(self.slot_for(view), peer, evidence, "catchup evidence") {
            warn!(%stale_view, %err, "failed to send catchup evidence");
        }
    }
}

/// Garbage collection scope.
#[derive(Debug, Clone, Copy)]
pub enum GcScope {
    /// GC is invoked on local view changes.
    Local(ViewNumber),
    /// GC is invoked on local decided views.
    Decided(ViewNumber),
    /// GC is invoked on a view that advanced via timeout certificate.
    Timeout(ViewNumber),
}

/// Whether `consensus` lacks the certificate of `kind` at `view` of `epoch`
/// and would still act on it.
fn wants_certificate<T: NodeType>(
    consensus: &Consensus<T>,
    kind: CertificateKind,
    view: ViewNumber,
    epoch: EpochNumber,
) -> bool {
    match kind {
        CertificateKind::Certificate1 => consensus.wants_cert1(view, epoch),
        CertificateKind::Certificate2 => consensus.wants_cert2(view, epoch),
    }
}

/// Whether `consensus` still wants the certificate of `kind` at `view` of
/// `epoch`, and if so whether `verifiers` hold a copy of it, and whether
/// they can verify one before a stake table is loaded.
fn wanted_for_fetch<T: NodeType>(
    consensus: &Consensus<T>,
    verifiers: &CertVerifiers<T>,
    kind: CertificateKind,
    view: ViewNumber,
    epoch: EpochNumber,
) -> Wanted {
    if !wants_certificate(consensus, kind, view, epoch) {
        return Wanted::No;
    }
    let key = ViewEpoch(view, epoch);
    match kind {
        // The `Certificate1` of an epoch root is verified with its state
        // certificate, by a verifier of its own.
        CertificateKind::Certificate1 => match (
            wanted_given_copies(&verifiers.cert1, key),
            wanted_given_copies(&verifiers.epoch_root, key),
        ) {
            (Wanted::Yes, wanted) | (wanted, Wanted::Yes) => wanted,
            (Wanted::AwaitingStakeTable, Wanted::AwaitingStakeTable) => Wanted::AwaitingStakeTable,
            _ => Wanted::Verifying,
        },
        CertificateKind::Certificate2 => wanted_given_copies(&verifiers.cert2, key),
    }
}

/// What a fetch of a certificate the node lacks is told, given the copies
/// `verifier` holds of it under `key`.
fn wanted_given_copies<T, C>(verifier: &CertVerifier<T, C>, key: C::Key) -> Wanted
where
    T: NodeType,
    C: Verifiable<T> + Send + 'static,
{
    if verifier.awaits_stake_table(key) {
        Wanted::AwaitingStakeTable
    } else if verifier.is_pending(key) {
        Wanted::Verifying
    } else {
        Wanted::Yes
    }
}

/// The admissible window around `current`.
pub(crate) fn is_epoch_admissible(epoch: EpochNumber, current: EpochNumber) -> bool {
    current.saturating_sub(EPOCH_CHANGE_LOOKBEHIND) <= *epoch
        && *epoch <= current.saturating_add(EPOCH_CHANGE_LOOKAHEAD)
}

/// A stored proposal as it was before it was stored, as far as it can be
/// rebuilt.
///
/// The stored form has no field for `next_epoch_justify_qc`, the Cert2 of
/// the block before that the first block of an epoch carries. `anchor_cert2`
/// is that certificate when the anchor is that block. The leader signs the
/// leaf commitment, which does not cover the field, so the proposal need not
/// get back the very certificate it came with.
fn restored_proposal<T: NodeType>(
    stored: &SignedProposal<T, QuorumProposalWrapper<T>>,
    anchor_cert2: Option<&Certificate2<T>>,
    epoch_length: EpochLength,
) -> SignedProposal<T, Proposal<T>> {
    let mut data = Proposal::from(stored.data.clone());
    data.next_epoch_justify_qc = anchor_cert2
        .filter(|cert2| {
            epoch_length.position(cert2.data.block_number).is_last()
                && cert2.data.leaf_commit == data.justify_qc.data.leaf_commit
        })
        .cloned();
    SignedProposal {
        data,
        signature: stored.signature.clone(),
        _pd: std::marker::PhantomData,
    }
}

/// Whether a peer fetching `proposal` accepts it, short of verifying its
/// certificates: those were verified before it was stored.
///
/// A peer drops its request on the first answer, so one it refuses costs it
/// the proposal until it asks again.
fn servable<T: NodeType>(
    membership: &EpochMembershipCoordinator<T>,
    proposal: &SignedProposal<T, Proposal<T>>,
) -> Result<(), Unservable> {
    well_formed(&proposal.data, membership.epoch_length())?;
    if !is_signed_by_leader(membership, proposal) {
        return Err(Unservable::NotLeaderSigned);
    }
    Ok(())
}

/// Reason a stored proposal is not [served](servable) to peers.
#[derive(Debug, thiserror::Error)]
enum Unservable {
    /// A first block of an epoch restored without `next_epoch_justify_qc`:
    /// see [`restored_proposal`].
    #[error(transparent)]
    Malformed(#[from] MalformedProposal),

    /// A row written before the leader's signature was stored, or one whose
    /// leader is not known yet.
    #[error("not signed by the leader of its view")]
    NotLeaderSigned,
}

/// Whether `proposal` carries the signature of its view's leader, as a peer
/// fetching it requires.
///
/// Also false while the leader of its epoch is not known: only a verified
/// copy is served.
fn is_signed_by_leader<T: NodeType>(
    membership: &EpochMembershipCoordinator<T>,
    proposal: &SignedProposal<T, Proposal<T>>,
) -> bool {
    let leader = membership
        .leader_snapshot(proposal.data.epoch)
        .and_then(|epoch| epoch.leader(proposal.data.view_number).ok());
    let leaf: Leaf2<T> = proposal.data.clone().into();
    leader.is_some_and(|leader| leader.validate(&proposal.signature, leaf.commit().as_ref()))
}

/// A payload built locally and awaiting DA persistence.
struct PendingDa<T: NodeType> {
    epoch: EpochNumber,
    payload: T::BlockPayload,
    metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
    hashes: Vec<Commitment<T::Transaction>>,
}

type ProposalFetchResponseSender<T> =
    oneshot::Sender<Result<SignedProposal<T, Proposal<T>>, QueryError>>;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ProposalFetchKey<T: NodeType> {
    view: ViewNumber,
    leaf_commitment: Commitment<Leaf2<T>>,
}

impl<T: NodeType> ProposalFetchKey<T> {
    fn new(view: ViewNumber, leaf_commitment: Commitment<Leaf2<T>>) -> Self {
        Self {
            view,
            leaf_commitment,
        }
    }
}

#[derive(Default)]
struct PendingProposalFetches<T: NodeType> {
    pending: HashMap<ProposalFetchKey<T>, Vec<ProposalFetchResponseSender<T>>>,
}

impl<T: NodeType> PendingProposalFetches<T> {
    fn prune_closed(&mut self) {
        self.pending.retain(|_, responders| {
            responders.retain(|respond| !respond.is_closed());
            !responders.is_empty()
        });
    }

    fn contains_request(
        &mut self,
        view: ViewNumber,
        leaf_commitment: Commitment<Leaf2<T>>,
    ) -> bool {
        self.prune_closed();
        self.pending
            .contains_key(&ProposalFetchKey::new(view, leaf_commitment))
    }

    fn push(
        &mut self,
        view: ViewNumber,
        leaf_commitment: Commitment<Leaf2<T>>,
        respond: ProposalFetchResponseSender<T>,
    ) {
        self.pending
            .entry(ProposalFetchKey::new(view, leaf_commitment))
            .or_default()
            .push(respond);
    }

    fn gc(&mut self, view: ViewNumber) {
        self.pending.retain(|key, responders| {
            responders.retain(|respond| !respond.is_closed());
            key.view >= view && !responders.is_empty()
        });
    }

    fn resolve(&mut self, proposal: &SignedProposal<T, Proposal<T>>) {
        self.prune_closed();
        let view = proposal.data.view_number;
        let leaf_commitment = proposal_commitment(&proposal.data);
        let key = ProposalFetchKey::new(view, leaf_commitment);

        if let Some(responders) = self.pending.remove(&key) {
            for respond in responders {
                let _ = respond.send(Ok(proposal.clone()));
            }
        }
    }
}
