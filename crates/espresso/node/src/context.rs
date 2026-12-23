use std::{
    collections::{BTreeMap, HashSet},
    fmt::{Debug, Display},
    future::Future,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use async_lock::RwLock;
use derivative::Derivative;
use espresso_types::{
    AuthenticatedValidatorMap, NodeState, PubKey, Transaction, ValidatedState,
    v0::traits::{EventConsumer as PersistenceEventConsumer, SequencerPersistence},
    v0_3::{StakeTableError, consensus_scheme},
};
use futures::{
    future::join_all,
    stream::{BoxStream, Stream, StreamExt},
};
use hotshot_metrics::{Counter, Gauge, Histogram, Metrics};
use hotshot_new_protocol::{
    coordinator::Coordinator,
    leader_trace::{CsvLeaderTracer, LeaderTracerHandle},
    network::{Cliquenet, NetworkError, Role},
};
use hotshot_orchestrator::client::OrchestratorClient;
use hotshot_types::{
    HotShotConfig, PeerConfig, ValidatorConfig,
    addr::NetAddr,
    consensus::ConsensusMetricsValue,
    constants::EXTERNAL_EVENT_CHANNEL_SIZE,
    data::{EpochNumber, Leaf2, ViewNumber},
    drb::drb_difficulty_selector,
    epoch_membership::EpochMembershipCoordinator,
    initializer::{HotShotInitializer, load_start_epoch_info},
    message::UpgradeLock,
    network::NetworkConfig,
    new_protocol::CoordinatorEvent,
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey},
    },
    upgrade_config::UpgradeConfig,
    x25519,
};
use parking_lot::Mutex;
use request_response::RequestResponseConfig;
use tokio::{
    select, spawn,
    sync::{
        broadcast,
        mpsc::{channel, unbounded_channel},
        watch,
    },
    task::JoinHandle,
};
use tracing::{Instrument, Level, info};
use url::Url;
use versions::{NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, Version};

use crate::{
    SeqTypes, SequencerApiVersion,
    catchup::ParallelStateCatchup,
    consensus_handle::ConsensusHandle,
    external_event_handler::ExternalEventHandler,
    lc_contract_seed::LcContractSeed,
    proposal_fetcher::ProposalFetcherConfig,
    request_response::{
        RequestResponseProtocol,
        data_source::{DataSource, Storage as RequestResponseStorage},
        network::Sender as RequestResponseSender,
        recipient_source::RecipientSource,
    },
    state_signature::{self, DecidedLeaf, StateSignatureMemStorage, StateSigner},
};

/// Inbound request-response messages are dropped (not queued) when this channel is full. A node
/// catching up has many batched requests in flight, each answered by up to `request_batch_size`
/// peers per batch interval, so this must comfortably exceed that fan-in.
const REQUEST_RESPONSE_CHANNEL_CAPACITY: usize = 256;

/// Responders block on the outbound channel while holding request-response admission permits.
const OUTBOUND_MESSAGE_CHANNEL_CAPACITY: usize = 128;

/// The sequencer context contains a consensus handle and other sequencer specific information.
#[derive(Derivative, Clone)]
#[derivative(Debug(bound = ""))]
pub struct SequencerContext<P: SequencerPersistence> {
    #[derivative(Debug = "ignore")]
    consensus_handle: Arc<ConsensusHandle<SeqTypes, Arc<P>>>,

    #[derivative(Debug = "ignore")]
    persistence: Arc<P>,

    /// The request-response protocol
    #[derivative(Debug = "ignore")]
    #[allow(dead_code)]
    pub request_response_protocol: RequestResponseProtocol<P>,

    /// Light client state signatures produced by the state signer task.
    state_signatures: Arc<RwLock<StateSignatureMemStorage>>,

    /// An orchestrator to wait for before starting consensus, with the peer config this node
    /// registered there.
    #[derivative(Debug = "ignore")]
    wait_for_orchestrator: Option<(Arc<OrchestratorClient>, PeerConfig<SeqTypes>)>,

    /// Background tasks to shut down when the node is dropped.
    tasks: TaskList,

    detached: bool,

    node_state: NodeState,

    network_config: NetworkConfig<SeqTypes>,

    #[derivative(Debug = "ignore")]
    validator_config: ValidatorConfig<SeqTypes>,
}

impl<P> SequencerContext<P>
where
    P: SequencerPersistence,
{
    #[tracing::instrument(skip_all, fields(node_id = initializer.instance_state().node_id))]
    #[allow(clippy::too_many_arguments)]
    pub async fn init<F>(
        network_config: NetworkConfig<SeqTypes>,
        upgrade: versions::Upgrade,
        validator_config: ValidatorConfig<SeqTypes>,
        membership_coordinator: EpochMembershipCoordinator<SeqTypes>,
        initializer: HotShotInitializer<SeqTypes>,
        anchor_view: Option<ViewNumber>,
        storage: Option<RequestResponseStorage>,
        state_catchup: ParallelStateCatchup,
        persistence: Arc<P>,
        coordinator_network: F,
        state_relay_server: Option<Url>,
        metrics: &dyn Metrics,
        stake_table_capacity: usize,
        event_consumer: impl PersistenceEventConsumer + 'static,
        proposal_fetcher_cfg: ProposalFetcherConfig,
        empty_block_delay: Duration,
        block_sizes: BTreeMap<Version, u64>,
        leader_trace_dir: Option<PathBuf>,
    ) -> anyhow::Result<Self>
    where
        F: AsyncFnOnce(UpgradeLock<SeqTypes>) -> Result<Cliquenet<SeqTypes>, NetworkError>,
    {
        let config = &network_config.config;
        let pub_key = validator_config.public_key;
        tracing::info!(%pub_key, "initializing consensus");
        let upgrade_lock = restored_upgrade_lock(upgrade, &initializer);
        let version = running_version(&upgrade_lock);
        ensure!(
            version >= NEW_PROTOCOL_VERSION,
            "the chain runs version {version}, which predates the new protocol \
             ({NEW_PROTOCOL_VERSION}), the only consensus this node runs"
        );

        let instance_state = initializer.instance_state().clone();

        // Stick our node ID in `metrics` so it is easily accessible via the status API.
        metrics
            .create_gauge("node_index".into(), None)
            .set(instance_state.node_id as usize);

        // Start L1 client if it isn't already.
        instance_state.l1_client.spawn_tasks().await;

        info!(target: "announce", ?initializer, "starting up sequencer context with initializer");

        let stake_table = config.hotshot_stake_table();
        let stake_table_commit = stake_table.commitment(stake_table_capacity)?;
        let stake_table_epoch = None;
        let should_vote =
            state_signature::should_vote(&stake_table, &validator_config.state_public_key);

        seed_membership(&membership_coordinator, config, &upgrade_lock, &initializer).await;

        // Before the anchor `apply_epoch` in `connect_startup_peers`, which can start a catchup.
        let mut stake_table_backfill = None;
        if let Some(seed) = LcContractSeed::new(&instance_state.chain_config, metrics) {
            stake_table_backfill = Some(seed.install(&membership_coordinator));
        }

        let mut coordinator_network = coordinator_network(upgrade_lock.clone()).await?;

        let l1_finalized_peers = connect_startup_peers(
            &mut coordinator_network,
            &membership_coordinator,
            &initializer,
            startup_selection_versions(
                version,
                upgrade_lock
                    .decided_upgrade_cert()
                    .map(|cert| cert.data.old_version),
            ),
            &[
                pub_key,
                crate::own_consensus_key(&validator_config, SchemeId::SlhDsa),
            ],
            validator_config
                .x25519_keypair
                .as_ref()
                .map(|keypair| keypair.public_key()),
        )
        .await?;
        let network_sender = coordinator_network.sender().clone();

        // Restore the persisted lock so the new protocol resumes with the lock
        // it actually held, not the older decided-anchor QC.
        let locked_qc = persistence
            .load_high_qc2()
            .await
            .context("loading persisted locked QC")?;
        // And the epoch boundary certificate a re-vote and the next epoch's
        // first block name.
        let boundary_qc = persistence
            .load_boundary_qc2()
            .await
            .context("loading persisted boundary QC")?;
        let anchor_cert2 = persistence
            .load_cert2(initializer.anchor_leaf().view_number())
            .await
            .context("loading the anchor's cert2")?;

        let leader_tracer = leader_trace_dir
            .map(|dir| {
                let node_id = instance_state.node_id;
                let path = dir.join(format!("leader_trace_node{node_id}.csv"));
                CsvLeaderTracer::new(node_id, &path)
                    .map(|tracer| Arc::new(tracer) as LeaderTracerHandle)
                    .with_context(|| format!("creating leader trace {}", path.display()))
            })
            .transpose()?;

        let (external_tx, external_rx) = unbounded_channel();
        let coordinator = Coordinator::maker()
            .membership_coordinator(membership_coordinator.clone())
            .network(coordinator_network)
            .initializer(&initializer)
            .upgrade_lock(upgrade_lock.clone())
            .private_key(validator_config.private_key.clone())
            .state_private_key(validator_config.state_private_key.clone())
            .stake_table_capacity(stake_table_capacity)
            .timeout_duration(Duration::from_secs(10))
            .empty_block_delay(empty_block_delay)
            .block_sizes(block_sizes)
            .storage(Arc::clone(&persistence))
            .metrics(metrics)
            .consensus_metrics(ConsensusMetricsValue::new(metrics))
            .maybe_locked_qc(locked_qc)
            .maybe_boundary_qc(boundary_qc)
            .maybe_anchor_cert2(anchor_cert2)
            .maybe_leader_tracer(leader_tracer)
            .upgrade_config(UpgradeConfig {
                start_proposing_view: config.start_proposing_view,
                stop_proposing_view: config.stop_proposing_view,
                start_voting_view: config.start_voting_view,
                stop_voting_view: config.stop_voting_view,
                start_proposing_time: config.start_proposing_time,
                stop_proposing_time: config.stop_proposing_time,
                start_voting_time: config.start_voting_time,
                stop_voting_time: config.stop_voting_time,
            })
            .external_tx(external_tx)
            .make();

        let consensus_handle = Arc::new(ConsensusHandle::new(
            coordinator,
            external_rx,
            upgrade_lock,
            membership_coordinator.clone(),
            &initializer,
            EXTERNAL_EVENT_CHANNEL_SIZE,
            metrics,
        ));

        let mut state_signer = StateSigner::new(
            validator_config.state_private_key.clone(),
            validator_config.state_public_key.clone(),
            stake_table_commit,
            stake_table_epoch,
            stake_table_capacity,
            should_vote,
        );
        if let Some(url) = state_relay_server {
            state_signer = state_signer.with_relay_server(url);
        }

        // Create the channel for sending outbound messages from the external event handler
        let (outbound_message_sender, outbound_message_receiver) =
            channel(OUTBOUND_MESSAGE_CHANNEL_CAPACITY);
        let (request_response_sender, request_response_receiver) =
            channel(REQUEST_RESPONSE_CHANNEL_CAPACITY);

        // Configure the request-response protocol
        let request_response_config = RequestResponseConfig {
            incoming_request_ttl: Duration::from_secs(40),
            incoming_request_timeout: Duration::from_secs(5),
            request_batch_size: 5,
            request_batch_interval: Duration::from_secs(2),
            // Permits are held while a response is derived (possibly from SQL), and a peer
            // catching up legitimately issues several distinct requests concurrently
            max_incoming_requests: 32,
            max_incoming_requests_per_key: 4,
        };

        // Create the request-response protocol
        let request_response_protocol = RequestResponseProtocol::new(
            request_response_config,
            RequestResponseSender::new(outbound_message_sender),
            request_response_receiver,
            RecipientSource {
                memberships: membership_coordinator.clone(),
                consensus_handle: consensus_handle.clone(),
                public_key: validator_config.public_key,
                slh_dsa_key: PubKey::from_private_for(
                    &validator_config.private_key,
                    SchemeId::SlhDsa,
                ),
                l1_finalized_peers,
                network: network_sender,
            },
            DataSource {
                node_state: instance_state.clone(),
                storage,
                persistence: persistence.clone(),
                consensus_handle: consensus_handle.clone(),
            },
            validator_config.public_key,
            validator_config.private_key.clone(),
        );

        // Add the request-response protocol to the list of providers for state catchup. Since the interior is mutable,
        // the request-response protocol will now retroactively be used anywhere we passed in the original struct (e.g. in consensus
        // itself)
        state_catchup.add_provider(Arc::new(request_response_protocol.clone()));

        // Create the external event handler
        let mut tasks = TaskList::default();
        // After `add_provider`: the backfill fetches through the complete catchup provider.
        if let Some(backfill) = stake_table_backfill {
            tasks.spawn(
                "stake table backfill",
                backfill.run(membership_coordinator.clone()),
            );
        }
        let external_event_handler = ExternalEventHandler::new(
            &mut tasks,
            request_response_sender,
            outbound_message_receiver,
            consensus_handle.clone(),
            pub_key,
            metrics
                .subgroup("request_response".into())
                .create_counter("inbound_dropped".into(), None)
                .into(),
        )
        .await
        .with_context(|| "Failed to create external event handler")?;

        Ok(Self::new(
            consensus_handle,
            persistence,
            state_signer,
            external_event_handler,
            request_response_protocol,
            instance_state,
            network_config,
            validator_config,
            event_consumer,
            anchor_view,
            proposal_fetcher_cfg,
            metrics,
        )
        .with_task_list(tasks))
    }

    /// Constructor
    #[allow(clippy::too_many_arguments)]
    fn new(
        consensus_handle: Arc<ConsensusHandle<SeqTypes, Arc<P>>>,
        persistence: Arc<P>,
        state_signer: StateSigner<SequencerApiVersion>,
        external_event_handler: ExternalEventHandler,
        request_response_protocol: RequestResponseProtocol<P>,
        node_state: NodeState,
        network_config: NetworkConfig<SeqTypes>,
        validator_config: ValidatorConfig<SeqTypes>,
        event_consumer: impl PersistenceEventConsumer + 'static,
        anchor_view: Option<ViewNumber>,
        proposal_fetcher_cfg: ProposalFetcherConfig,
        metrics: &dyn Metrics,
    ) -> Self {
        let events = consensus_handle.event_stream();

        let node_id = node_state.node_id;
        let mut ctx = Self {
            consensus_handle,
            persistence: persistence.clone(),
            state_signatures: Arc::clone(&state_signer.signatures),
            request_response_protocol,
            tasks: Default::default(),
            detached: false,
            wait_for_orchestrator: None,
            node_state,
            network_config,
            validator_config,
        };

        // Spawn proposal fetching tasks.
        proposal_fetcher_cfg.spawn(
            &mut ctx.tasks,
            ctx.consensus_handle.clone(),
            persistence.clone(),
            metrics,
        );

        // Shared between the event loop and the background decide processor.
        let event_consumer = Arc::new(event_consumer);

        // Wakes the background decide processor. `watch` coalesces: the processor is cursor-driven,
        // so it only needs the latest decided view.
        let (decide_tx, decide_rx) = watch::channel::<DecideSignal>(None);

        // Background decide processor: query-service ingestion + GC, decoupled from the event loop.
        ctx.spawn(
            "decide processor",
            process_decided_events_task(
                persistence.clone(),
                event_consumer.clone(),
                decide_rx,
                anchor_view,
                DecideProcessorMetrics::new(metrics),
            ),
        );

        let (signer_tx, signer_rx) = broadcast::channel(SIGNER_QUEUE_CAPACITY);
        ctx.spawn(
            "state signer",
            sign_decided_leaves(ctx.consensus_handle.clone(), state_signer, signer_rx),
        );

        // Event loop. On a decide this only does the leaf write, then signals `decide_tx`.
        ctx.spawn(
            "event handler",
            handle_events(
                node_id,
                events,
                persistence,
                signer_tx,
                external_event_handler,
                event_consumer,
                decide_tx,
            ),
        );

        ctx
    }

    /// Wait for a signal from the orchestrator before starting consensus.
    ///
    /// `peer_config` is what this node registered with the orchestrator. `/ready` posts it
    /// again, and the orchestrator equality-checks it against `known_nodes_with_stake`.
    pub fn wait_for_orchestrator(
        mut self,
        client: OrchestratorClient,
        peer_config: PeerConfig<SeqTypes>,
    ) -> Self {
        self.wait_for_orchestrator = Some((Arc::new(client), peer_config));
        self
    }

    /// Add a list of tasks to the given context.
    pub(crate) fn with_task_list(mut self, tasks: TaskList) -> Self {
        self.tasks.extend(tasks);
        self
    }

    /// Return the light client state signatures this node has produced.
    pub fn state_signatures(&self) -> Arc<RwLock<StateSignatureMemStorage>> {
        self.state_signatures.clone()
    }

    /// Stream consensus events.
    pub fn event_stream(&self) -> BoxStream<'static, CoordinatorEvent<SeqTypes>> {
        self.consensus_handle.event_stream()
    }

    pub async fn submit_transaction(&self, tx: Transaction) -> anyhow::Result<()> {
        self.consensus_handle.submit_transaction(tx).await
    }

    pub fn consensus_handle(&self) -> Arc<ConsensusHandle<SeqTypes, Arc<P>>> {
        self.consensus_handle.clone()
    }

    pub fn validator_config(&self) -> &ValidatorConfig<SeqTypes> {
        &self.validator_config
    }

    pub fn upgrade_lock(&self) -> UpgradeLock<SeqTypes> {
        self.consensus_handle.upgrade_lock()
    }

    pub async fn shutdown_consensus(&self) {
        self.consensus_handle.shut_down().await
    }

    pub async fn decided_leaf(&self) -> Leaf2<SeqTypes> {
        self.consensus_handle.decided_leaf().await
    }

    pub async fn state(&self, view: ViewNumber) -> Option<Arc<ValidatedState>> {
        self.consensus_handle.state(view).await
    }

    pub async fn decided_state(&self) -> Option<Arc<ValidatedState>> {
        self.consensus_handle.decided_state().await
    }

    pub fn node_id(&self) -> u64 {
        self.node_state.node_id
    }

    pub fn node_state(&self) -> NodeState {
        self.node_state.clone()
    }

    pub fn persistence(&self) -> Arc<P> {
        self.persistence.clone()
    }

    /// Start participating in consensus.
    pub async fn start_consensus(&self) {
        if let Some((orchestrator_client, peer_config)) = &self.wait_for_orchestrator {
            tracing::warn!("waiting for orchestrated start");
            orchestrator_client
                .wait_for_all_nodes_ready(PeerConfig::to_bytes(peer_config))
                .await;
        } else {
            // the network config was loaded from storage or fetched from
            // peers, so there is no need of orchestrator
            // This is the normal path for a node rejoining an existing network.
            tracing::info!("no orchestrator configured");
        }
        tracing::warn!("starting consensus");
        self.consensus_handle.start_consensus().await;
    }

    /// Spawn a background task attached to this context.
    ///
    /// When this context is dropped or [`shut_down`](Self::shut_down), background tasks will be
    /// cancelled in the reverse order that they were spawned.
    pub fn spawn(&mut self, name: impl Display, task: impl Future<Output: Debug> + Send + 'static) {
        self.tasks.spawn(name, task);
    }

    /// Spawn a short-lived background task attached to this context.
    ///
    /// When this context is dropped or [`shut_down`](Self::shut_down), background tasks will be
    /// cancelled in the reverse order that they were spawned.
    ///
    /// The only difference between a short-lived background task and a [long-lived](Self::spawn)
    /// one is how urgently logging related to the task is treated.
    pub fn spawn_short_lived(
        &mut self,
        name: impl Display,
        task: impl Future<Output: Debug> + Send + 'static,
    ) {
        self.tasks.spawn_short_lived(name, task);
    }

    /// Stop participating in consensus.
    pub async fn shut_down(&mut self) {
        tracing::info!("shutting down SequencerContext");
        self.consensus_handle.shut_down().await;
        self.tasks.shut_down();
        self.node_state.l1_client.shut_down_tasks().await;

        // Since we've already shut down, we can set `detached` so the drop
        // handler doesn't call `shut_down` again.
        self.detached = true;
    }

    /// Wait for consensus to complete.
    ///
    /// Under normal conditions, this function will block forever, which is a convenient way of
    /// keeping the main thread from exiting as long as there are still active background tasks.
    /// It returns once the coordinator has stopped, so a node whose coordinator died exits
    /// instead of serving its last state.
    pub async fn join(&mut self) {
        select! {
            () = self.tasks.join() => {},
            () = self.consensus_handle.stopped() => tracing::error!("coordinator stopped"),
        }
    }

    /// Allow this node to continue participating in consensus even after it is dropped.
    pub fn detach(&mut self) {
        // Set `detached` so the drop handler doesn't call `shut_down`.
        self.detached = true;
    }

    /// Get the network config
    pub fn network_config(&self) -> NetworkConfig<SeqTypes> {
        self.network_config.clone()
    }
}

/// A decided certificate at or below the configured base is from a completed upgrade; kept, it
/// would make `UpgradeLock::version` fail once the target moves on.
fn restored_upgrade_lock(
    upgrade: versions::Upgrade,
    initializer: &HotShotInitializer<SeqTypes>,
) -> UpgradeLock<SeqTypes> {
    let decided_upgrade_certificate = initializer
        .decided_upgrade_certificate()
        .filter(|cert| cert.data.new_version > upgrade.base)
        .cloned();
    tracing::info!(?upgrade, ?decided_upgrade_certificate, "resuming consensus");
    UpgradeLock::from_certificate(upgrade, &decided_upgrade_certificate)
}

/// The version the chain runs now: the decided upgrade's, or the base when none was decided.
fn running_version(upgrade_lock: &UpgradeLock<SeqTypes>) -> Version {
    upgrade_lock
        .decided_upgrade_cert()
        .map(|cert| cert.data.new_version)
        .unwrap_or(upgrade_lock.upgrade().base)
}

/// Applies the stored anchor's epoch to `network` and dials the active validators at the L1
/// finalized block that it does not hold, selected at each of `versions` and named by the scheme
/// of that selection (see [`startup_selection_versions`]). Returns the keys of all of them with
/// connect info, without the node's own keys `own_keys` and without any entry for `own_x25519`.
///
/// Held keys keep the connect info of the held tables, which may be older than L1's. A dial error
/// fails startup. The first `apply_epoch` for a higher epoch with a table drops the dialed peers
/// outside that epoch's window.
async fn connect_startup_peers(
    network: &mut Cliquenet<SeqTypes>,
    membership_coordinator: &EpochMembershipCoordinator<SeqTypes>,
    initializer: &HotShotInitializer<SeqTypes>,
    versions: Vec<Version>,
    own_keys: &[PubKey],
    own_x25519: Option<x25519::PublicKey>,
) -> anyhow::Result<Vec<PubKey>> {
    // Dials the N-1/N/N+1 window of the stored anchor; a node behind it is seeded after start.
    let anchor_epoch = initializer
        .anchor_leaf()
        .epoch(initializer.epoch_height())
        .unwrap_or_else(EpochNumber::genesis);
    if let Err(err) = network.apply_epoch(anchor_epoch, membership_coordinator) {
        tracing::warn!(%anchor_epoch, %err, "coordinator apply_epoch failed at startup");
    }

    let instance_state = initializer.instance_state();
    if instance_state.chain_config.stake_table_contract.is_none() {
        return Ok(Vec::new());
    }

    let started = Instant::now();
    let held = network.sender().peer_keys();
    let l1_finalized_peers = {
        let l1_block = instance_state
            .l1_client
            .finalized_number_within_wait()
            .await
            .context("dialing the validators active on L1")?;
        let mut selections = Vec::new();
        for version in versions {
            match membership_coordinator
                .membership()
                .fetcher()
                .validator_set_at(l1_block, version)
                .await
            {
                Ok(set) => selections.push((version, set)),
                Err(err) if is_no_valid_validators(&err) => {},
                Err(err) => return Err(err.context("dialing the validators active on L1")),
            }
        }
        let validators = startup_validators(
            selections
                .iter()
                .map(|(version, set)| (*version, set.active_validators())),
            own_x25519.as_ref(),
        );
        let (l1_active_keys, targets) =
            startup_dial_targets(own_keys, validators.into_iter(), &held);
        let targets = targets
            .into_iter()
            .map(|(key, (x25519_key, addr))| (key, (x25519_key.into(), addr)))
            .collect();
        network
            .add_peers(Role::Active, targets)
            .context("dialing the validators active on L1")?;
        l1_active_keys
    };
    info!(
        target: "announce::catchup",
        %anchor_epoch,
        l1_finalized_peers = l1_finalized_peers.len(),
        duration_ms = started.elapsed().as_millis() as u64,
        "startup peers"
    );
    Ok(l1_finalized_peers)
}

/// Whether `err` is the stake table having no valid validator, which leaves nothing to dial.
fn is_no_valid_validators(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<StakeTableError>(),
        Some(StakeTableError::NoValidValidators)
    )
}

/// The versions at which startup selects the validators active on L1: the running version, and
/// the version that a decided upgrade to the signing version started from.
///
/// The two epochs after that upgrade were selected below the signing version, so they run on BLS
/// keys and may hold validators without an SLH-DSA key.
fn startup_selection_versions(running: Version, upgraded_from: Option<Version>) -> Vec<Version> {
    let mut versions = vec![running];
    if let Some(from) = upgraded_from
        && from < SLH_DSA_VERSION
        && running >= SLH_DSA_VERSION
    {
        versions.push(from);
    }
    versions
}

/// The validators of each selection, each named by its key of the scheme of the version it was
/// selected at, with its x25519 key and address. A name is listed once. A validator whose x25519
/// key is `own_x25519` is the node itself and is left out under every name.
fn startup_validators<'a>(
    selections: impl IntoIterator<Item = (Version, &'a AuthenticatedValidatorMap)>,
    own_x25519: Option<&x25519::PublicKey>,
) -> Vec<(PubKey, Option<x25519::PublicKey>, Option<NetAddr>)> {
    let mut listed = HashSet::new();
    selections
        .into_iter()
        .flat_map(|(version, validators)| {
            let scheme = consensus_scheme(version);
            validators
                .values()
                .filter_map(move |validator| Some((validator.consensus_key(scheme)?, validator)))
        })
        .filter(|(_, validator)| {
            own_x25519.is_none_or(|own| validator.x25519_key.as_ref() != Some(own))
        })
        .filter(|(key, _)| listed.insert(*key))
        .map(|(key, validator)| (key, validator.x25519_key, validator.p2p_addr.clone()))
        .collect()
}

/// A validator key with its x25519 key and address.
type DialTarget = (PubKey, (x25519::PublicKey, NetAddr));

/// The keys of the `validators` other than `own_keys` that have an x25519 key and an address, and
/// the `(key, (x25519 key, address))` of those that `held` lacks.
fn startup_dial_targets(
    own_keys: &[PubKey],
    validators: impl Iterator<Item = (PubKey, Option<x25519::PublicKey>, Option<NetAddr>)>,
    held: &HashSet<PubKey>,
) -> (Vec<PubKey>, Vec<DialTarget>) {
    let connectable: Vec<_> = validators
        .filter(|(key, ..)| !own_keys.contains(key))
        .filter_map(|(key, x25519_key, p2p_addr)| Some((key, (x25519_key?, p2p_addr?))))
        .collect();
    let keys = connectable.iter().map(|(key, _)| *key).collect();
    let to_dial = connectable
        .into_iter()
        .filter(|(key, _)| !held.contains(key))
        .collect();
    (keys, to_dial)
}

async fn seed_membership(
    membership_coordinator: &EpochMembershipCoordinator<SeqTypes>,
    config: &HotShotConfig<SeqTypes>,
    upgrade_lock: &UpgradeLock<SeqTypes>,
    initializer: &HotShotInitializer<SeqTypes>,
) {
    membership_coordinator.set_drb_difficulty_selector(drb_difficulty_selector(config));

    let running_version = running_version(upgrade_lock);
    let membership = membership_coordinator.membership();
    for da_committee in &config.da_committees {
        if running_version >= da_committee.start_version {
            membership.add_da_committee(
                da_committee.start_epoch.into(),
                da_committee.committee.clone(),
            );
        }
    }

    load_start_epoch_info(membership_coordinator, initializer.start_epoch_info()).await;
}

impl<P: SequencerPersistence> Drop for SequencerContext<P> {
    fn drop(&mut self) {
        if !self.detached {
            // Spawn a task to shut down the context
            let consensus_handle = self.consensus_handle.clone();
            let tasks_clone = self.tasks.clone();
            let node_state_clone = self.node_state.clone();

            spawn(async move {
                tracing::info!("shutting down SequencerContext");
                consensus_handle.shut_down().await;
                tasks_clone.shut_down();
                node_state_clone.l1_client.shut_down_tasks().await;
            });

            // Set `detached` so the drop handler doesn't call `shut_down` again.
            self.detached = true;
        }
    }
}

/// Latest decided view, sent from the event loop to the background decide processor. `None` is
/// the initial/no-op value of the `watch` channel.
type DecideSignal = Option<ViewNumber>;

/// Metrics for the background decide processor. `backlog` (decided - processed) is the key signal:
/// sustained growth means staging tables accumulate (no data lost, but disk grows).
struct DecideProcessorMetrics {
    last_decided: Arc<dyn Gauge>,
    last_processed: Arc<dyn Gauge>,
    backlog: Arc<dyn Gauge>,
    duration: Arc<dyn Histogram>,
    failures: Arc<dyn Counter>,
}

impl DecideProcessorMetrics {
    fn new(metrics: &(impl Metrics + ?Sized)) -> Self {
        let metrics = metrics.subgroup("decide_processor".into());
        Self {
            last_decided: metrics
                .create_gauge("last_decided".into(), Some("view".into()))
                .into(),
            last_processed: metrics
                .create_gauge("last_processed".into(), Some("view".into()))
                .into(),
            backlog: metrics
                .create_gauge("backlog".into(), Some("view".into()))
                .into(),
            duration: metrics
                .create_histogram("process_duration".into(), Some("seconds".into()))
                .into(),
            failures: metrics.create_counter("failures".into(), None).into(),
        }
    }
}

#[tracing::instrument(skip_all, fields(node_id))]
async fn handle_events<P, C>(
    node_id: u64,
    mut events: impl Stream<Item = CoordinatorEvent<SeqTypes>> + Unpin,
    persistence: Arc<P>,
    signer_tx: broadcast::Sender<DecidedLeaf>,
    external_event_handler: ExternalEventHandler,
    event_consumer: Arc<C>,
    decide_tx: watch::Sender<DecideSignal>,
) where
    P: SequencerPersistence,
    C: PersistenceEventConsumer + 'static,
{
    while let Some(event) = events.next().await {
        tracing::debug!(node_id, ?event, "consensus event");

        match &event {
            CoordinatorEvent::ExternalMessageReceived { source_keys, data } => {
                if let Err(err) = external_event_handler
                    .handle_event(source_keys.clone(), data)
                    .await
                {
                    tracing::warn!("Failed to handle external message: {:?}", err);
                }
            },
            CoordinatorEvent::BlockPayloadReconstructed { .. } => {
                // Forward straight to the consumer: reconstructed payloads might not yet
                // have been stored by consensus storage,
                // Query service verifies the block against a decided leaf before storing it.
                if let Err(err) = event_consumer.handle_event(&event).await {
                    tracing::warn!("failed to handle reconstructed payload: {err:#}");
                }
            },
            CoordinatorEvent::LateCertificate2 { .. } => {
                // Forward straight to the consumer: consensus storage does not keep a cert2
                // that comes after its leaf was decided, so a decide read back from it never
                // carries one. Query service verifies the cert2 against the decided leaf
                // before storing it.
                if let Err(err) = event_consumer.handle_event(&event).await {
                    tracing::warn!("failed to handle late cert2: {err:#}");
                }
            },
            _ => {},
        }

        if let Some(leaf) = DecidedLeaf::from_event(&event) {
            let _ = signer_tx.send(leaf);
        }

        // Critical path: only persist the decided leaves, then signal the background processor.
        // Signalling after the persist means it never reads ahead of committed state.
        if let Some(signal) = persistence
            .persist_event(&event, event_consumer.as_ref())
            .await
        {
            // Keep the max view: a gap-fill decide signals an *older* view
            // and must not hide a newer, unconsumed tip signal.
            decide_tx.send_modify(|current| match current {
                Some(view) if *view > signal => {},
                _ => *current = Some(signal),
            });
        }
    }
}

/// Decides the signer may fall behind by before it drops the oldest ones.
const SIGNER_QUEUE_CAPACITY: usize = 128;

/// Signs and relays the newest leaf of every decide, in order, off the event loop, because a
/// relay post can take as long as its HTTP timeout. The relay needs a threshold of signatures on
/// one height, so every node must sign the same heights. Signing every decide keeps that while
/// posts fall behind, and dropping only the oldest once the queue is full keeps it as well.
async fn sign_decided_leaves<P>(
    consensus_handle: Arc<ConsensusHandle<SeqTypes, Arc<P>>>,
    mut state_signer: StateSigner<SequencerApiVersion>,
    mut leaves: broadcast::Receiver<DecidedLeaf>,
) where
    P: SequencerPersistence,
{
    loop {
        match leaves.recv().await {
            Ok(leaf) => {
                state_signer
                    .handle_decide(&leaf, consensus_handle.as_ref())
                    .await;
            },
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "state signer fell behind, dropped oldest decides");
            },
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

const PROCESS_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// Turns persisted decided leaves into query-service decide events and GCs processed data.
/// Decoupled from [`handle_events`] so slow ingestion/GC can't stall (or drop) consensus events;
/// cursor-driven, so it can lag without losing data.
#[tracing::instrument(skip_all)]
async fn process_decided_events_task<P, C>(
    persistence: Arc<P>,
    consumer: Arc<C>,
    mut decide_rx: watch::Receiver<DecideSignal>,
    anchor_view: Option<ViewNumber>,
    metrics: DecideProcessorMetrics,
) where
    P: SequencerPersistence,
    C: PersistenceEventConsumer + 'static,
{
    // Highest view confirmed processed, for the backlog gauge. Floored at the anchor view; the
    // cursor reported below raises it.
    let mut last_processed = anchor_view.map(|v| v.u64()).unwrap_or(0);

    // Process leaves persisted before a previous shutdown but not yet handled.
    if let Some(view) = anchor_view {
        match persistence
            .process_decided_events(view, consumer.as_ref())
            .await
        {
            Ok(processed) => {
                if let Some(v) = processed {
                    last_processed = last_processed.max(v.u64());
                }
            },
            Err(err) => tracing::warn!(
                "failed to process decided leaves on startup, chain may not be up to date: {err:#}"
            ),
        }
    }

    // Reused on a timeout to re-attempt the most recent decide when no new one has arrived.
    let mut latest: DecideSignal = None;

    loop {
        // Wait for the next decide, retrying the most recent one if none arrives within the timeout.
        match tokio::time::timeout(PROCESS_RETRY_INTERVAL, decide_rx.changed()).await {
            Ok(Ok(())) => latest = *decide_rx.borrow_and_update(),
            Ok(Err(_)) => {
                tracing::info!("decide signal channel closed, stopping decide processor");
                return;
            },
            Err(_) => {}, // Timed out; fall through to retry `latest`.
        }

        let Some(view) = latest else {
            continue;
        };
        let decided = view.u64();
        metrics.last_decided.set(decided as usize);
        metrics
            .backlog
            .set(decided.saturating_sub(last_processed) as usize);

        let start = Instant::now();
        let result = persistence
            .process_decided_events(view, consumer.as_ref())
            .await;
        metrics.duration.add_point(start.elapsed().as_secs_f64());

        match result {
            Ok(processed) => {
                // Advance from the real cursor, not `decided`: if ingestion/GC lagged, `processed`
                // stays behind and the backlog gauge reflects it.
                if let Some(v) = processed {
                    last_processed = last_processed.max(v.u64());
                }
                // reset latest if we have processed all the decided leaves
                if let Some(view) = latest
                    && last_processed >= view.u64()
                {
                    latest = None;
                }
                metrics.last_processed.set(last_processed as usize);
                metrics
                    .backlog
                    .set(decided.saturating_sub(last_processed) as usize);
            },
            Err(err) => {
                // Cursor not advanced, so this range is retried next iteration; no data is lost.
                metrics.failures.add(1);
                tracing::warn!(?view, "deferred decide processing failed: {err:#}");
            },
        }
    }
}

#[derive(Debug, Default, Clone)]
#[allow(clippy::type_complexity)]
pub struct TaskList(Arc<Mutex<Vec<(String, JoinHandle<()>)>>>);

macro_rules! spawn_with_log_level {
    ($this:expr, $lvl:expr, $name:expr, $task: expr) => {
        let name = $name.to_string();
        let task = {
            let name = name.clone();
            let span = tracing::span!($lvl, "background task", name);
            spawn(
                async move {
                    tracing::event!($lvl, "spawning background task");
                    let res = $task.await;
                    tracing::event!($lvl, ?res, "background task exited");
                }
                .instrument(span),
            )
        };
        $this.0.lock().push((name, task));
    };
}

impl TaskList {
    /// Spawn a background task attached to this [`TaskList`].
    ///
    /// When this [`TaskList`] is dropped or [`shut_down`](Self::shut_down), background tasks will
    /// be cancelled in the reverse order that they were spawned.
    pub fn spawn(&mut self, name: impl Display, task: impl Future<Output: Debug> + Send + 'static) {
        spawn_with_log_level!(self, Level::INFO, name, task);
    }

    /// Spawn a short-lived background task attached to this [`TaskList`].
    ///
    /// When this [`TaskList`] is dropped or [`shut_down`](Self::shut_down), background tasks will
    /// be cancelled in the reverse order that they were spawned.
    ///
    /// The only difference between a short-lived background task and a [long-lived](Self::spawn)
    /// one is how urgently logging related to the task is treated.
    pub fn spawn_short_lived(
        &mut self,
        name: impl Display,
        task: impl Future<Output: Debug> + Send + 'static,
    ) {
        spawn_with_log_level!(self, Level::DEBUG, name, task);
    }

    /// Stop all background tasks.
    pub fn shut_down(&self) {
        let tasks: Vec<(String, JoinHandle<()>)> = self.0.lock().drain(..).collect();
        for (name, task) in tasks.into_iter().rev() {
            tracing::info!(name, "cancelling background task");
            task.abort();
        }
    }

    /// Wait for all background tasks to complete.
    pub async fn join(&mut self) {
        let tasks: Vec<(String, JoinHandle<()>)> = self.0.lock().drain(..).collect();
        join_all(tasks.into_iter().map(|(_, task)| task)).await;
    }

    pub fn extend(&mut self, tasks: TaskList) {
        self.0.lock().extend(
            tasks
                .0
                .lock()
                .drain(..)
                .collect::<Vec<(String, JoinHandle<()>)>>(),
        );
    }
}

impl Drop for TaskList {
    fn drop(&mut self) {
        self.shut_down()
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, U256};
    use espresso_types::v0_3::{AuthenticatedValidator, RegisteredValidator};
    use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
    use hotshot_types::{
        light_client::StateVerKey,
        signature_key::BLSPubKey,
        slh_dsa::SlhDsaPubKey,
        traits::signature_key::{SignatureKey, StateSignatureKey},
    };
    use rstest::rstest;
    use versions::version;

    use super::*;

    fn key(i: u64) -> PubKey {
        PubKey::generated_from_seed_indexed([0; 32], i).0
    }

    fn x25519_key() -> Option<x25519::PublicKey> {
        Some(x25519::Keypair::generate().unwrap().public_key())
    }

    fn addr() -> Option<NetAddr> {
        Some("127.0.0.1:9000".parse().unwrap())
    }

    /// Only the typed no-validators error, with or without added context, leaves nothing to dial.
    #[rstest]
    #[case::no_validators(anyhow::Error::new(StakeTableError::NoValidValidators), true)]
    #[case::no_validators_with_context(
        anyhow::Error::new(StakeTableError::NoValidValidators).context("construct"),
        true
    )]
    #[case::other_stake_table_error(
        anyhow::Error::new(StakeTableError::BlsKeyAlreadyUsed("k".into())),
        false
    )]
    #[case::unrelated(anyhow::anyhow!("failed to fetch stake table events"), false)]
    fn is_no_valid_validators_cases(#[case] err: anyhow::Error, #[case] expected: bool) {
        assert_eq!(is_no_valid_validators(&err), expected);
    }

    /// A validator is listed when it has an x25519 key and an address and is not the node itself, and
    /// dialed when it is also not held.
    #[rstest]
    #[case::complete(false, true, true, false, true, true)]
    #[case::held(true, true, true, false, true, false)]
    #[case::no_x25519_key(false, false, true, false, false, false)]
    #[case::no_address(false, true, false, false, false, false)]
    #[case::held_without_address(true, true, false, false, false, false)]
    #[case::own_key(false, true, true, true, false, false)]
    fn startup_dial_targets_cases(
        #[case] held: bool,
        #[case] has_key: bool,
        #[case] has_addr: bool,
        #[case] is_own: bool,
        #[case] listed: bool,
        #[case] dialed: bool,
    ) {
        let validator = (
            key(1),
            has_key.then(x25519_key).flatten(),
            has_addr.then(addr).flatten(),
        );
        let held = if held {
            HashSet::from([key(1)])
        } else {
            HashSet::new()
        };
        let own_key = if is_own { key(1) } else { key(9) };

        let (keys, targets) = startup_dial_targets(&[own_key], [validator].into_iter(), &held);

        assert_eq!(keys, if listed { vec![key(1)] } else { vec![] });
        assert_eq!(
            targets.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            if dialed { vec![key(1)] } else { vec![] }
        );
    }

    /// Around the upgrade to 0.8 the node is named by its BLS key and by its SLH-DSA key. A
    /// validator under any of `own_keys` is the node itself, in any order of `own_keys`, and is
    /// neither listed nor dialed; the other validators are both. The same key given twice, by a
    /// node without an SLH-DSA secret, leaves out only that key.
    #[test]
    fn startup_dial_targets_leave_out_every_own_key() {
        let validators: Vec<_> = (1..=3).map(|i| (key(i), x25519_key(), addr())).collect();

        for (own, others) in [
            (vec![1, 2], vec![3]),
            (vec![2, 1], vec![3]),
            (vec![1, 1], vec![2, 3]),
        ] {
            let own_keys: Vec<_> = own.iter().map(|&i| key(i)).collect();

            let (mut keys, mut targets) =
                startup_dial_targets(&own_keys, validators.iter().cloned(), &HashSet::new());

            let mut expected_keys: Vec<_> = others.iter().map(|&i| key(i)).collect();
            let mut expected_targets: Vec<DialTarget> = validators
                .iter()
                .filter(|(key, ..)| expected_keys.contains(key))
                .map(|(key, x25519_key, addr)| (*key, (x25519_key.unwrap(), addr.clone().unwrap())))
                .collect();
            keys.sort();
            expected_keys.sort();
            targets.sort();
            expected_targets.sort();
            assert_eq!(keys, expected_keys, "listed with own keys {own:?}");
            assert_eq!(targets, expected_targets, "dialed with own keys {own:?}");
        }
    }

    /// Startup selects at the running version, and also at the old version of a decided upgrade
    /// that crosses the signing version 0.8, running version first. An upgrade on one side of 0.8,
    /// or no upgrade, adds nothing.
    #[rstest]
    #[case::no_upgrade_below_signing(version(0, 7), None, vec![version(0, 7)])]
    #[case::no_upgrade_at_signing(version(0, 8), None, vec![version(0, 8)])]
    #[case::upgrade_to_signing(
        version(0, 8),
        Some(version(0, 7)),
        vec![version(0, 8), version(0, 7)]
    )]
    #[case::upgrade_across_signing(
        version(0, 9),
        Some(version(0, 7)),
        vec![version(0, 9), version(0, 7)]
    )]
    #[case::upgrade_below_signing(version(0, 7), Some(version(0, 6)), vec![version(0, 7)])]
    #[case::upgrade_above_signing(version(0, 9), Some(version(0, 8)), vec![version(0, 9)])]
    fn startup_selects_at_the_old_version_only_across_the_signing_version(
        #[case] running: Version,
        #[case] upgraded_from: Option<Version>,
        #[case] expected: Vec<Version>,
    ) {
        assert_eq!(startup_selection_versions(running, upgraded_from), expected);
    }

    /// A selection below 0.8 names a validator by its BLS key, one at 0.8 or above by its SLH-DSA
    /// key, each with the validator's x25519 key and address.
    #[rstest]
    #[case::new_protocol(version(0, 6), false)]
    #[case::below_signing(version(0, 7), false)]
    #[case::signing(version(0, 8), true)]
    #[case::above_signing(version(0, 9), true)]
    fn startup_validators_name_a_selection_by_its_scheme(
        #[case] selected_at: Version,
        #[case] by_slh_dsa: bool,
    ) {
        let validators = selection([validator(1, Keys::Both)]);

        let listed = startup_validators([(selected_at, &validators)], None);

        let expected = if by_slh_dsa {
            slh_dsa_entry(1)
        } else {
            bls_entry(1)
        };
        assert_eq!(sorted(listed), vec![expected]);
    }

    /// In the two epochs after the upgrade to 0.8, startup lists the BLS-only validator of the 0.7
    /// selection by its BLS key, the SLH-DSA-only validator of the 0.8 selection by its SLH-DSA
    /// key, and the validator with both keys by both, with the same x25519 key and address.
    #[test]
    fn startup_validators_list_both_names_after_the_upgrade_to_signing() {
        let (new, old) = window_selections();

        let listed = startup_validators([(version(0, 8), &new), (version(0, 7), &old)], None);

        assert_eq!(
            sorted(listed),
            sorted(vec![
                bls_entry(1),
                bls_entry(2),
                slh_dsa_entry(2),
                slh_dsa_entry(3)
            ])
        );
    }

    /// A validator without a key of its selection's scheme is left out of that selection; the
    /// other validators of the selection stay.
    #[rstest]
    #[case::slh_dsa_selection_without_slh_dsa_key(version(0, 8), Keys::Bls, slh_dsa_entry(2))]
    #[case::bls_selection_without_bls_key(version(0, 7), Keys::SlhDsa, bls_entry(2))]
    fn startup_validators_leave_out_a_validator_without_the_key_of_its_scheme(
        #[case] selected_at: Version,
        #[case] lacking_keys: Keys,
        #[case] expected: Entry,
    ) {
        let validators = selection([validator(1, lacking_keys), validator(2, Keys::Both)]);

        let listed = startup_validators([(selected_at, &validators)], None);

        assert_eq!(sorted(listed), vec![expected]);
    }

    /// A validator in two selections of the same scheme is listed once.
    #[rstest]
    #[case::bls(version(0, 7), version(0, 6), bls_entry(1))]
    #[case::slh_dsa(version(0, 9), version(0, 8), slh_dsa_entry(1))]
    fn startup_validators_list_a_name_once(
        #[case] first: Version,
        #[case] second: Version,
        #[case] expected: Entry,
    ) {
        let first_validators = selection([validator(1, Keys::Both)]);
        let second_validators = selection([validator(1, Keys::Both)]);

        let listed = startup_validators(
            [(first, &first_validators), (second, &second_validators)],
            None,
        );

        assert_eq!(listed, vec![expected]);
    }

    /// The validator whose x25519 key is the node's own is left out under every name it has; the
    /// other validators stay. Without an own x25519 key nobody is left out.
    #[rstest]
    #[case::bls_only_validator(Some(1))]
    #[case::validator_with_both_keys(Some(2))]
    #[case::slh_dsa_only_validator(Some(3))]
    #[case::key_of_no_validator(Some(9))]
    #[case::no_own_key(None)]
    fn startup_validators_leave_out_the_own_x25519_key_under_every_name(
        #[case] own_seed: Option<u8>,
    ) {
        let (new, old) = window_selections();
        let own_x25519 = own_seed.and_then(x25519_key_of);

        let listed = startup_validators(
            [(version(0, 8), &new), (version(0, 7), &old)],
            own_x25519.as_ref(),
        );

        let expected = [
            (1, bls_entry(1)),
            (2, bls_entry(2)),
            (2, slh_dsa_entry(2)),
            (3, slh_dsa_entry(3)),
        ]
        .into_iter()
        .filter(|(seed, _)| Some(*seed) != own_seed)
        .map(|(_, entry)| entry)
        .collect();
        assert_eq!(sorted(listed), sorted(expected));
    }

    /// No selections, or only empty ones, list no validator.
    #[rstest]
    #[case::no_selections(&[])]
    #[case::empty_selections(&[version(0, 8), version(0, 7)])]
    fn startup_validators_of_empty_selections_are_empty(#[case] selected_at: &[Version]) {
        let empty = AuthenticatedValidatorMap::default();

        let listed = startup_validators(selected_at.iter().map(|at| (*at, &empty)), None);

        assert_eq!(listed, vec![]);
    }

    /// A validator as `startup_validators` lists it: its name, x25519 key and address.
    type Entry = (PubKey, Option<x25519::PublicKey>, Option<NetAddr>);

    /// The consensus keys a test validator registered.
    #[derive(Clone, Copy, Debug)]
    enum Keys {
        Bls,
        SlhDsa,
        Both,
    }

    /// The 0.8 and 0.7 selections of the window after the upgrade to 0.8: validator 1 has only a
    /// BLS key and is in the 0.7 one, validator 3 has only an SLH-DSA key and is in the 0.8 one,
    /// and validator 2 has both keys and is in both.
    fn window_selections() -> (AuthenticatedValidatorMap, AuthenticatedValidatorMap) {
        let new = selection([validator(2, Keys::Both), validator(3, Keys::SlhDsa)]);
        let old = selection([validator(1, Keys::Bls), validator(2, Keys::Both)]);
        (new, old)
    }

    fn selection(
        validators: impl IntoIterator<Item = AuthenticatedValidator<BLSPubKey>>,
    ) -> AuthenticatedValidatorMap {
        validators
            .into_iter()
            .map(|validator| (validator.account, validator))
            .collect()
    }

    fn validator(seed: u8, keys: Keys) -> AuthenticatedValidator<BLSPubKey> {
        let has_bls = matches!(keys, Keys::Bls | Keys::Both);
        let has_slh_dsa = matches!(keys, Keys::SlhDsa | Keys::Both);
        AuthenticatedValidator::try_from(RegisteredValidator {
            account: Address::repeat_byte(seed),
            stake_table_key: has_bls.then(|| bls_key_of(seed)),
            state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
            stake: U256::from(100),
            commission: 0,
            delegators: Default::default(),
            authenticated: true,
            x25519_key: x25519_key_of(seed),
            p2p_addr: addr_of(seed),
            slh_dsa_key: has_slh_dsa.then(|| SlhDsaKeyBytes::from(slh_dsa_bytes_of(seed))),
        })
        .unwrap()
    }

    fn bls_entry(seed: u8) -> Entry {
        (
            PubKey::Bls(bls_key_of(seed)),
            x25519_key_of(seed),
            addr_of(seed),
        )
    }

    fn slh_dsa_entry(seed: u8) -> Entry {
        let key = SlhDsaPubKey::try_from(slh_dsa_bytes_of(seed).as_slice()).unwrap();
        (PubKey::SlhDsa(key), x25519_key_of(seed), addr_of(seed))
    }

    fn bls_key_of(seed: u8) -> BLSPubKey {
        BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0
    }

    fn slh_dsa_bytes_of(seed: u8) -> [u8; 32] {
        [seed; 32]
    }

    fn x25519_key_of(seed: u8) -> Option<x25519::PublicKey> {
        Some(
            x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                .unwrap()
                .public_key(),
        )
    }

    fn addr_of(seed: u8) -> Option<NetAddr> {
        Some(format!("127.0.0.{seed}:9000").parse().unwrap())
    }

    /// The entries in a fixed order, so lists compare without their order but with repeats.
    fn sorted(mut entries: Vec<Entry>) -> Vec<Entry> {
        entries.sort();
        entries
    }
}
