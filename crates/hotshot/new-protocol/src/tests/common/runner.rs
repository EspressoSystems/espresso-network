use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    net::IpAddr,
    time::Duration,
};

use async_broadcast::Sender;
use bon::Builder;
use cliquenet::noise::Protocol;
use committable::{Commitment, Committable};
use hotshot_example_types::{
    block_types::TestTransaction, membership::fetcher::ExternalMessage, node_types::TestTypes,
    storage_types::TestStorage,
};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo,
    addr::NetAddr,
    data::{EpochNumber, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    message::UpgradeLock,
    simple_certificate::TimeoutEvidence,
    simple_vote::HasEpoch,
    vote::HasViewNumber,
    x25519::Keypair,
};
use tokio::{
    select,
    sync::{
        mpsc::{self, UnboundedSender},
        oneshot,
    },
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info};

use crate::{
    cert_fetch::FETCH_GRACE,
    cert_verifier::ValidCert,
    client::ClientApi,
    consensus::{ConsensusInput, ConsensusOutput},
    coordinator::{Coordinator, error::Severity},
    message::{ConsensusMessage, Message, MessageType, OpaqueMessage, Unchecked},
    network::{Cliquenet, Inbound},
    tests::common::{
        coordinator_builder::{UpgradeSetup, build_test_coordinator},
        runner_types::{MembershipSetup, NodeKeys, NodeMembership, RunnerTypes},
        utils::{StakeTableSchedule, apply_recorded, record_preamble},
    },
    trace,
};

/// Extra inbound-message drop predicate for every node's network:
/// `(node index, message) -> drop?`.
pub type DropInbound<T = TestTypes> =
    std::sync::Arc<dyn Fn(usize, &Message<T, Unchecked>) -> bool + Send + Sync>;

/// Extra setup of every node's membership, run on it once it is built.
pub type MembershipHook<T = TestTypes> =
    std::sync::Arc<dyn Fn(usize, &EpochMembershipCoordinator<T>) + Send + Sync>;

/// Action to apply to a node at a specific view.
#[derive(Clone, Debug)]
pub struct NodeChange {
    /// Node index to modify.
    pub idx: usize,
    /// Action to perform.
    pub action: NodeAction,
}

/// Actions that can be applied to a node during a test.
#[derive(Clone, Debug)]
pub enum NodeAction {
    /// Restart: shut down the node and create a fresh coordinator. With
    /// `persistent_storage` the node resumes from its persisted decided
    /// anchor and action records; otherwise it starts from genesis
    /// (blank state).
    Restart,
    /// Like `Restart`, but rebind the node's cliquenet listener to the
    /// given address. Other nodes must learn the new address through the
    /// stake table (`StakeTableSchedule::addr_overrides`).
    RestartAt(NetAddr),
    /// Start: bring a node that was initially offline into the network
    /// with a fresh coordinator from genesis.
    Start,
    /// Shutdown: take the node offline for the rest of the run. Views it
    /// leads afterwards are not predicted from `down_nodes`; list them in
    /// `expected_failed_views`, or the run fails with `NotEnoughDecided`
    /// for the first such view.
    Shutdown,
}

/// A multi-node integration test of [`TestTypes`] nodes.
pub type TestRunner = NetworkRunner<TestTypes>;

/// Configuration for a multi-node integration test.
#[derive(Builder)]
pub struct NetworkRunner<T: RunnerTypes> {
    /// Number of nodes in the test network.
    #[builder(default = 5)]
    num_nodes: usize,

    /// Number of leaves each node must decide before the test passes.
    #[builder(default = 10)]
    target_decisions: usize,

    /// Maximum wall-clock time before the test is considered failed.
    #[builder(default = Duration::from_secs(300))]
    max_runtime: Duration,

    /// Epoch height passed to each coordinator (0 = no epochs).
    #[builder(default = 100)]
    epoch_height: u64,

    /// Per-node view timeout duration.
    #[builder(default = Duration::from_secs(5))]
    view_timeout: Duration,

    /// How long a node waits, after the first hint for a certificate, before
    /// it asks for it.
    #[builder(default = FETCH_GRACE)]
    cert_fetch_grace: Duration,

    /// Views that are expected to timeout.  If a node times out in a view
    /// not in this set the test fails.  If a node decides a leaf for a view
    /// in this set the test also fails.
    #[builder(default)]
    expected_failed_views: BTreeSet<ViewNumber>,

    /// Views excluded from correctness verification entirely.  Used by
    /// full-restart tests where whether a view in the crash/recovery window
    /// decides or times out is nondeterministic.
    #[builder(default)]
    tolerated_failed_views: BTreeSet<ViewNumber>,

    /// Reuse each node's `TestStorage` across `NodeAction::Restart` instead
    /// of starting from blank storage.
    #[builder(default)]
    persistent_storage: bool,

    /// Per-node storage, created at the start of `run()`.  Exposed so tests
    /// can inspect persisted state (e.g. the action log) after a run.
    #[builder(skip)]
    node_storages: Vec<TestStorage<T>>,

    /// Node indices that are offline for the entire test.  Down nodes do
    /// not run a coordinator.  Views where a down node is leader are
    /// expected to timeout.
    #[builder(default)]
    down_nodes: BTreeSet<usize>,

    /// Per-epoch stake table schedule shared by all nodes.  When unset, all
    /// `num_nodes` are members of every epoch.  Incompatible with
    /// `down_nodes`: failed-view prediction assumes the full committee leads.
    stake_table_schedule: Option<StakeTableSchedule>,

    /// The epoch from which a dual-key network names validators by their
    /// SLH-DSA keys. Without an override, dual-key nodes follow decided root versions.
    key_switch_epoch: Option<u64>,

    /// Write every node's trace to this directory, whatever `NP_TRACE_DIR`
    /// says.
    #[builder(into)]
    trace_dir: Option<std::path::PathBuf>,

    /// Pairs of nodes that cannot connect to each other: both sides get an
    /// unreachable address for their counterpart.  Order within a pair does
    /// not matter.  Incompatible with `stake_table_schedule`, whose connect
    /// infos would heal the partition.
    #[builder(default)]
    blocked_pairs: BTreeSet<(usize, usize)>,

    /// Views whose VID share broadcasts a node never receives, per node.
    ///
    /// The node still gets the proposal, its own share fragments and every
    /// vote, so it takes full part in the view and simply cannot reconstruct
    /// its block: the deficit the payload fetch exists for, which breaking a
    /// link cannot reproduce.
    #[builder(default)]
    starved_of_shares: BTreeMap<usize, BTreeSet<ViewNumber>>,

    /// Per-node listener IP overrides (default `127.0.0.1`).  Cliquenet
    /// validates inbound connections by source IP only, and loopback dials
    /// always originate from `127.0.0.1` regardless of the dialer's bind
    /// address.  A node registered on a distinct loopback IP (Linux only;
    /// macOS does not alias `127.0.0.0/8`) therefore has its own outbound
    /// dials rejected by its peers and is reachable only when peers dial
    /// the address registered for it — which makes address propagation
    /// through the stake table load-bearing instead of being papered over
    /// by the node's own dials.
    #[builder(default)]
    node_ips: BTreeMap<usize, IpAddr>,

    /// Per-node overrides of `target_decisions` for the completion check.
    /// A validator removed from the stake table stops deciding once its
    /// membership ends and only needs to reach its smaller target.
    #[builder(default)]
    node_decision_targets: BTreeMap<usize, usize>,

    /// View-triggered node changes.  Each entry is `(view, changes)`.
    /// Changes are applied when any node first decides a leaf at or past
    /// the specified view.
    #[builder(default)]
    node_changes: Vec<(u64, Vec<NodeChange>)>,

    /// Timeout certificates applied to specific nodes' coordinators before
    /// they start, advancing their view past the rest of the network.
    /// Simulates certificates that formed while other nodes were down (the
    /// certs are not forwarded, so only the seeded nodes know them).
    #[builder(default)]
    initial_timeout_certs: BTreeMap<usize, Vec<TimeoutEvidence<T>>>,

    /// Messages specific nodes receive before they start, each as from the
    /// sender it names: what no node of the run would send.
    #[builder(default)]
    initial_messages: BTreeMap<usize, Vec<Message<T, Unchecked>>>,

    /// Unique transactions submitted while the network runs, round-robin over the live nodes.
    #[builder(default)]
    transactions: usize,

    /// Transaction commitments of each decided block, by view. Filled in by `run()`.
    #[builder(skip)]
    decided_transactions: BTreeMap<ViewNumber, Vec<Commitment<TestTransaction>>>,

    /// The version upgrade every node is configured for. Trivial by default.
    #[builder(default = versions::Upgrade::trivial(crate::helpers::test_version()))]
    upgrade: versions::Upgrade,

    /// Windows for the upgrade sub-protocol. Disabled by default.
    #[builder(default)]
    upgrade_config: hotshot_types::upgrade_config::UpgradeConfig,

    /// Extra inbound-message drop predicate installed on every node's
    /// network, combined with `starved_of_shares`.
    drop_inbound: Option<DropInbound<T>>,

    /// Extra setup of every node's membership, after the node type built it.
    membership_hook: Option<MembershipHook<T>>,

    /// Each node's `UpgradeLock`, exposed so tests can assert on decided
    /// upgrades after a run.
    #[builder(skip)]
    node_locks: Vec<Option<UpgradeLock<T>>>,

    /// The views each node timed out in, exposed so tests can assert that a
    /// node kept up: a run passes with one node behind, as long as a quorum
    /// decides every view.
    #[builder(skip)]
    node_timeouts: Vec<BTreeSet<ViewNumber>>,

    /// Each node's running task, which hands back the node's recorder when
    /// it stops.
    #[builder(skip)]
    node_tasks: Vec<Option<JoinHandle<trace::Recorder>>>,

    /// How to stop each running node gracefully.
    #[builder(skip)]
    cancels: HashMap<usize, oneshot::Sender<oneshot::Sender<()>>>,

    /// The recorders of the node starts that have stopped, written with the
    /// others when the run ends.
    #[builder(skip)]
    stopped_traces: Vec<trace::Recorder>,

    /// The label of the running test, which names its traces.
    #[builder(skip)]
    test_label: String,

    /// Whether [`NetworkRunner::run`] failed, which the traces note when
    /// the runner drops.
    #[builder(skip)]
    run_failed: bool,
}

/// Write the trace of every start of a node, once the test is done with the
/// runner. The traces are noted as failed if the run failed, or if the test
/// failed after it: a failing test drops the runner while its thread unwinds.
impl<T: RunnerTypes> Drop for NetworkRunner<T> {
    fn drop(&mut self) {
        let outcome = if self.run_failed || std::thread::panicking() {
            trace::Outcome::Failed
        } else {
            trace::Outcome::Passed
        };
        for trace in self.stopped_traces.drain(..) {
            if let Err(err) = trace.finish(outcome) {
                eprintln!("trace: cannot write a node's trace: {err}");
            }
        }
    }
}

#[derive(Debug)]
pub struct NodeProgress {
    pub idx: usize,
    pub decided: usize,
    pub target: usize,
    pub highest_view: Option<ViewNumber>,
    pub timed_out_views: BTreeSet<ViewNumber>,
    pub down: bool,
}

fn format_progress(progress: &[NodeProgress]) -> String {
    progress
        .iter()
        .map(|p| {
            let highest = p
                .highest_view
                .map_or_else(|| "none".to_string(), |v| v.to_string());
            let down = if p.down { " down" } else { "" };
            let timed_out = p
                .timed_out_views
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "node {} decided={}/{} highest={highest} timed_out=[{timed_out}]{down}",
                p.idx, p.decided, p.target
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug)]
pub enum TestError {
    Timeout {
        progress: Vec<NodeProgress>,
    },
    ChainDivergence {
        node: usize,
    },
    UnexpectedDecide {
        node: usize,
        view: ViewNumber,
    },
    NotEnoughDecided {
        view: ViewNumber,
        decided_count: usize,
        threshold: usize,
    },
    NotEnoughTimedOut {
        view: ViewNumber,
        timeout_count: usize,
        threshold: usize,
    },
}

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { progress } => write!(
                f,
                "timed out waiting for all nodes to decide: {}",
                format_progress(progress)
            ),
            Self::ChainDivergence { node } => {
                write!(f, "node {node} decided a different chain prefix")
            },
            Self::UnexpectedDecide { node, view } => {
                write!(
                    f,
                    "node {node} decided view {view} which was expected to fail"
                )
            },
            Self::NotEnoughDecided {
                view,
                decided_count,
                threshold,
            } => {
                write!(
                    f,
                    "not enough nodes decided view {view} decided_count={decided_count} \
                     threshold={threshold}"
                )
            },
            Self::NotEnoughTimedOut {
                view,
                timeout_count,
                threshold,
            } => {
                write!(
                    f,
                    "not enough nodes timed out view {view} timeout_count={timeout_count} \
                     threshold={threshold}"
                )
            },
        }
    }
}

enum NodeEvent {
    Decided(BTreeMap<ViewNumber, [u8; 32]>),
    DecidedTransactions(ViewNumber, Vec<Commitment<TestTransaction>>),
    TimedOut(ViewNumber),
}

struct TaggedEvent {
    idx: usize,
    generation: u64,
    event: NodeEvent,
}

impl<T: RunnerTypes> NetworkRunner<T> {
    fn initially_down_nodes(&self) -> BTreeSet<usize> {
        let mut down = self.down_nodes.clone();
        let mut first_action_seen: BTreeSet<usize> = BTreeSet::new();
        let mut sorted_changes: Vec<_> = self.node_changes.iter().collect();
        sorted_changes.sort_by_key(|(v, _)| *v);
        for (_, changes) in sorted_changes {
            for change in changes {
                if first_action_seen.insert(change.idx)
                    && matches!(change.action, NodeAction::Start)
                {
                    down.insert(change.idx);
                }
            }
        }
        down
    }

    /// Compute the views that will fail because their leader is a down node.
    /// Leader for view `v` is node `v % num_nodes`.
    fn failed_views_from_down_nodes(&self) -> BTreeSet<ViewNumber> {
        let mut result = BTreeSet::new();
        let mut successful = 0;
        let mut view = 1usize;
        loop {
            let vn = ViewNumber::new(view as u64);
            let leader = view % self.num_nodes;
            if self.down_nodes.contains(&leader) || self.expected_failed_views.contains(&vn) {
                result.insert(vn);
            } else {
                successful += 1;
                if successful >= self.target_decisions {
                    break;
                }
            }
            view += 1;
        }
        result
    }

    /// Whether a node change moves a node to another address.
    fn moves_a_node(&self) -> bool {
        self.node_changes
            .iter()
            .flat_map(|(_, changes)| changes)
            .any(|change| matches!(change.action, NodeAction::RestartAt(_)))
    }

    pub fn node_storages(&self) -> &[TestStorage<T>] {
        &self.node_storages
    }

    pub fn decided_transactions(&self) -> &BTreeMap<ViewNumber, Vec<Commitment<TestTransaction>>> {
        &self.decided_transactions
    }

    pub fn node_timeouts(&self) -> &[BTreeSet<ViewNumber>] {
        &self.node_timeouts
    }

    pub fn node_locks(&self) -> &[Option<UpgradeLock<T>>] {
        &self.node_locks
    }

    /// A node's upgrade lock, restored from its (possibly persisted) storage.
    async fn make_upgrade_lock(&mut self, idx: usize) -> UpgradeLock<T> {
        let decided_cert = self.node_storages[idx].decided_upgrade_certificate().await;
        let lock = UpgradeLock::from_certificate(self.upgrade, &decided_cert);
        self.node_locks[idx] = Some(lock.clone());
        lock
    }

    fn target_for(&self, idx: usize) -> usize {
        self.node_decision_targets
            .get(&idx)
            .copied()
            .unwrap_or(self.target_decisions)
    }

    fn timeout_error(
        &self,
        node_commits: &[BTreeMap<ViewNumber, [u8; 32]>],
        node_timeouts: &[BTreeSet<ViewNumber>],
        currently_down: &BTreeSet<usize>,
    ) -> TestError {
        TestError::Timeout {
            progress: node_commits
                .iter()
                .enumerate()
                .map(|(idx, commits)| NodeProgress {
                    idx,
                    decided: commits.len(),
                    target: self.target_for(idx),
                    highest_view: commits.keys().last().copied(),
                    timed_out_views: node_timeouts[idx].clone(),
                    down: currently_down.contains(&idx),
                })
                .collect(),
        }
    }

    /// Build a node's membership, honoring the stake table schedule if set.
    fn make_membership(
        &self,
        idx: usize,
        public_key: T::SignatureKey,
        connect_infos: &[PeerConnectInfo],
    ) -> NodeMembership<T> {
        let setup = MembershipSetup {
            num_nodes: self.num_nodes,
            epoch_height: self.epoch_height,
            schedule: self.stake_table_schedule.as_ref(),
            connect_infos,
            key_switch_epoch: self.key_switch_epoch.map(EpochNumber::new),
        };
        let membership = T::membership(&setup, public_key, self.node_storages[idx].clone());
        if let Some(hook) = &self.membership_hook {
            hook(idx, &membership.0);
        }
        membership
    }

    /// Run the network until every live node reaches its target, then stop
    /// every node.
    ///
    /// With a trace directory, or `NP_TRACE_DIR`, each start of a node
    /// writes its trace when the runner drops; see the [`Drop`] impl.
    pub async fn run(&mut self) -> Result<(), TestError> {
        // Read on the test's thread: node tasks run on the runtime's workers.
        self.test_label = trace::current_test_label();
        let result = self.run_nodes().await;
        self.run_failed |= result.is_err();
        self.stop_nodes().await;
        result
    }

    async fn run_nodes(&mut self) -> Result<(), TestError> {
        crate::logging::init_test_logging();

        assert!(
            self.stake_table_schedule.is_none() || self.down_nodes.is_empty(),
            "stake table schedules are incompatible with down_nodes: failed_views_from_down_nodes \
             assumes the full committee leads"
        );
        assert!(
            self.stake_table_schedule.is_none() || self.blocked_pairs.is_empty(),
            "stake table schedules are incompatible with blocked_pairs: scheduled connect infos \
             are applied at epoch changes and would heal the partition"
        );
        assert!(
            self.key_switch_epoch.is_none_or(|epoch| epoch >= 3),
            "key_switch_epoch must be 3 or later: epochs 1 and 2 run on the stake tables set at \
             genesis"
        );

        self.node_storages = (0..self.num_nodes)
            .map(|_| TestStorage::default())
            .collect();
        self.node_locks = vec![None; self.num_nodes];
        let initially_down = self.initially_down_nodes();
        self.node_tasks = Vec::with_capacity(self.num_nodes);
        let mut clients = Vec::new();
        let mut generations: Vec<u64> = vec![0; self.num_nodes];
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<TaggedEvent>();
        let mut currently_down = initially_down;

        // Generate keys and addresses for all nodes.
        let mut parties = (0..self.num_nodes)
            .map(|i| {
                let keys = T::node_keys(i);
                let keypair = Keypair::derive_from::<T::SignatureKey>(&keys.private_key).unwrap();
                let port = test_utils::reserve_tcp_port()
                    .expect("OS should have ephemeral ports available");
                let ip = self
                    .node_ips
                    .get(&i)
                    .copied()
                    .unwrap_or_else(|| std::net::Ipv4Addr::LOCALHOST.into());
                let addr = NetAddr::Inet(ip, port);
                (keypair, keys, addr)
            })
            .collect::<Vec<_>>();
        let dual_key = parties.iter().any(|(_, keys, _)| keys.all_keys.len() > 1);
        assert!(
            !dual_key || self.blocked_pairs.is_empty(),
            "a dual-key network is incompatible with blocked_pairs: every validator's connect \
             info carries its real address, so the first epoch change would heal the partition"
        );
        assert!(
            !dual_key || !self.moves_a_node(),
            "a dual-key network is incompatible with NodeAction::RestartAt: every validator's \
             connect info keeps its first address, so a moved node is unreachable under its \
             SLH-DSA key"
        );
        let connect_infos: Vec<PeerConnectInfo> = parties
            .iter()
            .map(|(kp, _, addr)| PeerConnectInfo {
                x25519_key: kp.public_key(),
                p2p_addr: addr.clone(),
            })
            .collect();

        // Nothing ever listens here; even if another test later reuses the
        // port, the handshake fails on the unexpected peer key.
        let unreachable_addr = NetAddr::Inet(
            std::net::Ipv4Addr::LOCALHOST.into(),
            test_utils::reserve_tcp_port().expect("OS should have ephemeral ports available"),
        );

        // Spawn one coordinator task per live node.  Each node gets its
        // own membership instance so they don't share internal state.
        for i in 0..parties.len() {
            let public_key = parties[i].1.genesis_key.clone();
            // Down nodes get their network when `NodeAction::Start` fires. Binding
            // the port here would leave it held until the discarded instance's server
            // task exits (release is asynchronous), racing the later rebind.
            if currently_down.contains(&i) {
                self.node_tasks.push(None);
                continue;
            }
            let upgrade_lock = self.make_upgrade_lock(i).await;
            let network = create_network(
                i,
                &parties,
                &self.blocked_pairs,
                self.starved_of_shares.get(&i).cloned().unwrap_or_default(),
                &unreachable_addr,
                &upgrade_lock,
                self.drop_inbound.clone(),
            )
            .await;

            let (membership, storage, client, external_events_tx) =
                self.make_membership(i, public_key, &connect_infos);
            clients.push(client.handle().clone());

            let (external_tx, external_rx) = mpsc::unbounded_channel();
            let mut coord = build_test_coordinator(
                i as u64,
                parties[i].1.private_key.clone(),
                network,
                membership,
                storage,
                client,
                self.epoch_height,
                self.view_timeout,
                self.cert_fetch_grace,
                UpgradeSetup {
                    lock: upgrade_lock,
                    config: self.upgrade_config.clone(),
                },
                external_tx,
            )
            .await;

            let generation = generations[i];
            let mut trace = self.recorder_for(i, generation, &coord);
            if let Some(certs) = self.initial_timeout_certs.get(&i) {
                for tc in certs {
                    let epoch = tc.epoch().expect("seeded timeout cert has an epoch");
                    let tc = ValidCert::new(tc.clone(), epoch);
                    apply_recorded(
                        &mut coord,
                        &mut trace,
                        ConsensusInput::TimeoutCertificate(tc),
                    );
                    for output in coord.outbox_mut().take() {
                        // Keep the seeded certs local to this node; the
                        // real network never delivered them to the others.
                        if matches!(output, ConsensusOutput::SendTimeoutCertificate(..)) {
                            continue;
                        }
                        let _ = coord.process_consensus_output(output);
                    }
                }
            }

            for message in self.initial_messages.get(&i).into_iter().flatten() {
                if let Some(input) = coord.on_network_message(Inbound::named(message.clone())) {
                    coord.apply_consensus(input);
                }
            }

            let tx = event_tx.clone();
            let (cancel_tx, cancel_rx) = oneshot::channel();
            self.cancels.insert(i, cancel_tx);
            self.node_tasks.push(Some(tokio::spawn(run_node(
                coord,
                external_rx,
                self.node_storages[i].clone(),
                tx,
                i,
                generation,
                external_events_tx,
                cancel_rx,
                trace,
            ))));
        }

        if self.transactions > 0 {
            tokio::spawn(submit_transactions(clients, self.transactions));
        }

        // Build pending changes sorted by view.
        let mut pending_changes: BTreeMap<u64, Vec<NodeChange>> = BTreeMap::new();
        for (view, changes) in &self.node_changes {
            pending_changes
                .entry(*view)
                .or_default()
                .extend(changes.clone());
        }

        let all_expected_failures = self.failed_views_from_down_nodes();

        // Collect decided leaf commits from each node until all live nodes reach the target.
        let mut node_commits: Vec<BTreeMap<ViewNumber, [u8; 32]>> =
            vec![BTreeMap::new(); self.num_nodes];
        let mut node_timeouts: Vec<BTreeSet<ViewNumber>> = vec![BTreeSet::new(); self.num_nodes];
        let mut max_decided_view: u64 = 0;

        let deadline = Instant::now() + self.max_runtime;
        while node_commits
            .iter()
            .enumerate()
            .any(|(i, s)| !currently_down.contains(&i) && s.len() < self.target_for(i))
        {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(self.timeout_error(&node_commits, &node_timeouts, &currently_down));
            };

            // Apply pending node changes when progress reaches their view.
            if !self.node_changes.is_empty() {
                let views_to_apply: Vec<u64> = pending_changes
                    .range(..=max_decided_view)
                    .map(|(&v, _)| v)
                    .collect();
                for view in views_to_apply {
                    let changes = pending_changes.remove(&view).unwrap();
                    for change in &changes {
                        info!(
                            node = change.idx,
                            view,
                            action = ?change.action,
                            "applying node change"
                        );
                        match &change.action {
                            NodeAction::Restart | NodeAction::RestartAt(_) | NodeAction::Start => {
                                // Stop the existing task, if any.
                                self.stop_node(change.idx).await;
                                if let NodeAction::RestartAt(addr) = &change.action {
                                    parties[change.idx].2 = addr.clone();
                                }
                                // Create a fresh coordinator; it resumes
                                // from the persisted anchor when storage is
                                // persistent, from genesis otherwise.
                                if self.persistent_storage {
                                    self.node_storages[change.idx].mark_restart().await;
                                } else {
                                    self.node_storages[change.idx] = TestStorage::default();
                                }
                                let upgrade_lock = self.make_upgrade_lock(change.idx).await;
                                let net = create_network(
                                    change.idx,
                                    &parties,
                                    &self.blocked_pairs,
                                    self.starved_of_shares
                                        .get(&change.idx)
                                        .cloned()
                                        .unwrap_or_default(),
                                    &unreachable_addr,
                                    &upgrade_lock,
                                    self.drop_inbound.clone(),
                                )
                                .await;
                                let (membership, storage, client, external_events_tx) = self
                                    .make_membership(
                                        change.idx,
                                        parties[change.idx].1.genesis_key.clone(),
                                        &connect_infos,
                                    );
                                let (external_tx, external_rx) = mpsc::unbounded_channel();
                                let coord = build_test_coordinator(
                                    change.idx as u64,
                                    parties[change.idx].1.private_key.clone(),
                                    net,
                                    membership,
                                    storage,
                                    client,
                                    self.epoch_height,
                                    self.view_timeout,
                                    self.cert_fetch_grace,
                                    UpgradeSetup {
                                        lock: upgrade_lock,
                                        config: self.upgrade_config.clone(),
                                    },
                                    external_tx,
                                )
                                .await;
                                // Bump the generation so stale events queued
                                // by the aborted task are ignored.
                                generations[change.idx] += 1;
                                let tx = event_tx.clone();
                                let generation = generations[change.idx];
                                let trace = self.recorder_for(change.idx, generation, &coord);
                                let (cancel_tx, cancel_rx) = oneshot::channel();
                                self.cancels.insert(change.idx, cancel_tx);
                                self.node_tasks[change.idx] = Some(tokio::spawn(run_node(
                                    coord,
                                    external_rx,
                                    self.node_storages[change.idx].clone(),
                                    tx,
                                    change.idx,
                                    generation,
                                    external_events_tx,
                                    cancel_rx,
                                    trace,
                                )));
                                currently_down.remove(&change.idx);
                                node_commits[change.idx] = BTreeMap::new();
                            },
                            NodeAction::Shutdown => {
                                self.stop_node(change.idx).await;
                                // Stale events queued by the stopped task are
                                // ignored from here on.
                                generations[change.idx] += 1;
                                currently_down.insert(change.idx);
                            },
                        }
                    }
                }
            }

            // Get the next event from any node, rather than polling each
            // node in sequence.  Stale events (from tasks aborted by a
            // restart) are filtered out via the generation counter.
            let tagged = match timeout(remaining, event_rx.recv()).await {
                Ok(Some(tagged)) => tagged,
                Ok(None) => unreachable!("run() holds event_tx for the whole loop"),
                Err(_) => {
                    return Err(self.timeout_error(&node_commits, &node_timeouts, &currently_down));
                },
            };
            if tagged.generation != generations[tagged.idx] {
                continue;
            }
            if node_commits[tagged.idx].len() >= self.target_for(tagged.idx) {
                continue;
            }
            match tagged.event {
                NodeEvent::Decided(commits) => {
                    if let Some(&max_v) = commits.keys().last() {
                        let v: u64 = *max_v;
                        if v > max_decided_view {
                            max_decided_view = v;
                        }
                    }
                    node_commits[tagged.idx] = commits;
                },
                NodeEvent::DecidedTransactions(view, commitments) => {
                    self.decided_transactions.entry(view).or_insert(commitments);
                },
                NodeEvent::TimedOut(view) => {
                    node_timeouts[tagged.idx].insert(view);
                },
            }
        }

        self.node_timeouts = node_timeouts;
        Self::verify_correctness(
            &node_commits,
            &self.node_timeouts,
            &all_expected_failures,
            &self.tolerated_failed_views,
            self.target_decisions,
            &currently_down,
        )
    }

    /// The recorder of start `generation` of node `idx`, which runs `coord`.
    ///
    /// A node that resumed from storage is marked as restarted: its steps do
    /// not show what it did before the restart, so a checker checks only the
    /// rules that do not read what the node owes.
    fn recorder_for(
        &self,
        idx: usize,
        generation: u64,
        coord: &Coordinator<T, TestStorage<T>>,
    ) -> trace::Recorder {
        let label = format!("{}-node{idx}-gen{generation}", self.test_label);
        let mut trace = match &self.trace_dir {
            Some(dir) => trace::Recorder::in_dir(dir, &label)
                .unwrap_or_else(|err| panic!("cannot create {}: {err}", dir.display())),
            // A run whose committees change across epochs is left out of the
            // suite's recording. Under slow timing the Lean checker reports
            // votes owed at such a boundary that the nodes did not cast, also
            // by a node outside the new committee: an open question for the
            // specification, and until it is settled a check that fails at
            // random. A test that names a trace directory still records.
            None if self.stake_table_schedule.is_some() => trace::Recorder::writing_to(None),
            None => trace::Recorder::new(&label),
        };
        let consensus = coord.consensus();
        let barred = consensus.restart_barred_view();
        if trace.recording() && barred > ViewNumber::genesis() {
            record_preamble(&mut trace, consensus);
            trace.restarted(barred);
        }
        trace
    }

    /// Stop node `idx` if it runs, and keep its recorder to write when the
    /// runner drops.
    async fn stop_node(&mut self, idx: usize) {
        // Gracefully, so it closes its cliquenet listener and flushes storage.
        if let Some(tx) = self.cancels.remove(&idx) {
            let (a, b) = oneshot::channel();
            if tx.send(a).is_ok() {
                let _ = b.await;
            }
        }
        if let Some(handle) = self.node_tasks.get_mut(idx).and_then(Option::take) {
            handle.abort();
            // A task aborted before it stopped has dropped its recorder, and
            // the drop wrote the trace.
            if let Ok(trace) = handle.await {
                self.stopped_traces.push(trace);
            }
        }
    }

    /// Stop every node, keeping its recorder.
    async fn stop_nodes(&mut self) {
        for idx in 0..self.node_tasks.len() {
            self.stop_node(idx).await;
        }
    }

    /// Verify that the collected per-node commits and timeouts are consistent:
    ///  - Views expected to fail were not decided by any node, and a quorum timed out.
    ///  - All other views were decided by a quorum, and all nodes that decided
    ///    agree on the same leaf commitment.
    fn verify_correctness(
        node_commits: &[BTreeMap<ViewNumber, [u8; 32]>],
        node_timeouts: &[BTreeSet<ViewNumber>],
        expected_failed_views: &BTreeSet<ViewNumber>,
        tolerated_failed_views: &BTreeSet<ViewNumber>,
        target_decisions: usize,
        down_nodes: &BTreeSet<usize>,
    ) -> Result<(), TestError> {
        let num_nodes = node_commits.len();
        let live_nodes = num_nodes - down_nodes.len();
        let threshold = live_nodes * 2 / 3;

        let last_view = expected_failed_views.len() + target_decisions;
        for v in 1..=last_view {
            let view = ViewNumber::new(v.try_into().unwrap());
            if tolerated_failed_views.contains(&view) {
                continue;
            }
            if expected_failed_views.contains(&view) {
                let mut timeout_count = 0;
                for (i, commits) in node_commits.iter().enumerate() {
                    if down_nodes.contains(&i) {
                        continue;
                    }
                    if commits.contains_key(&view) {
                        return Err(TestError::UnexpectedDecide { node: i, view });
                    }
                    if node_timeouts[i].contains(&view) {
                        timeout_count += 1;
                    }
                }
                if timeout_count < threshold {
                    return Err(TestError::NotEnoughTimedOut {
                        view,
                        timeout_count,
                        threshold,
                    });
                }
            } else {
                let mut reference = None;
                let mut decided_count = 0;
                for (i, commits) in node_commits.iter().enumerate() {
                    if down_nodes.contains(&i) {
                        continue;
                    }
                    let commit = commits.get(&view);
                    if commit.is_some() {
                        decided_count += 1;
                    }
                    match reference {
                        None => reference = commit,
                        Some(ref ref_commit) => {
                            if commit.is_some_and(|c| &c != ref_commit) {
                                return Err(TestError::ChainDivergence { node: i });
                            }
                        },
                    }
                }
                if decided_count < threshold {
                    return Err(TestError::NotEnoughDecided {
                        view,
                        decided_count,
                        threshold,
                    });
                }
            }
        }

        Ok(())
    }
}

/// Node `i`'s network: one cliquenet party per node, and one peer per key of
/// each node, all of a node's keys on its x25519 key and address.
async fn create_network<T: RunnerTypes>(
    i: usize,
    parties: &[(Keypair, NodeKeys<T>, NetAddr)],
    blocked_pairs: &BTreeSet<(usize, usize)>,
    starved_views: BTreeSet<ViewNumber>,
    unreachable_addr: &NetAddr,
    lock: &UpgradeLock<T>,
    drop_inbound: Option<DropInbound<T>>,
) -> Cliquenet<T> {
    let node_infos: Vec<PeerConnectInfo> = parties
        .iter()
        .enumerate()
        .map(|(j, (kp, _, addr))| {
            let blocked = blocked_pairs.contains(&(i, j)) || blocked_pairs.contains(&(j, i));
            PeerConnectInfo {
                x25519_key: kp.public_key(),
                p2p_addr: if blocked {
                    unreachable_addr.clone()
                } else {
                    addr.clone()
                },
            }
        })
        .collect();
    let peer_infos: Vec<(T::SignatureKey, PeerConnectInfo)> = parties
        .iter()
        .zip(&node_infos)
        .flat_map(|((_, keys, _), info)| {
            keys.all_keys
                .iter()
                .map(move |key| (key.clone(), info.clone()))
        })
        .collect();

    let config = cliquenet::Config::builder()
        .name("test")
        .keypair(parties[i].0.clone().into())
        .bind(parties[i].2.clone())
        .random_connect_delay(false)
        // Keep redials dense: a peer that dials a rebinding node's address
        // before its listener is up must retry within ~1s, not back off to
        // the default 15-30s tail, or the node misses its next leader slot.
        .connect_retry_delays([1, 1, 1, 2, 3, 5])
        .parties(
            node_infos
                .iter()
                .map(|info| (info.x25519_key.into(), info.p2p_addr.clone())),
        )
        .noise_protocols([(1.into(), Protocol::IK_25519_AesGcm_Blake2s)])
        .build();

    let met = Box::new(NoMetrics);

    let mut network = Cliquenet::create_with_config(
        parties[i].1.genesis_key.clone(),
        lock.clone(),
        config,
        peer_infos,
        met,
    )
    .await
    .unwrap();

    if !starved_views.is_empty() || drop_inbound.is_some() {
        network.drop_inbound(Box::new(move |message| {
            if matches!(
                &message.message_type,
                MessageType::Consensus(ConsensusMessage::VidShareBroadcast(share))
                    if starved_views.contains(&share.view_number())
            ) {
                return true;
            }
            drop_inbound.as_ref().is_some_and(|drop| drop(i, message))
        }));
    }

    network
}

/// Submits `count` unique transactions round-robin over `clients`, spaced out so that they
/// spread over many views.
async fn submit_transactions<T: RunnerTypes>(clients: Vec<ClientApi<T>>, count: usize) {
    for (i, client) in (0..count).zip(clients.iter().cycle()) {
        _ = client
            .submit_transaction(TestTransaction::new(i.to_le_bytes().to_vec()))
            .await;
        sleep(Duration::from_millis(20)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_node<T: RunnerTypes>(
    mut coord: Coordinator<T, TestStorage<T>>,
    mut external_rx: mpsc::UnboundedReceiver<OpaqueMessage<T::SignatureKey>>,
    storage: TestStorage<T>,
    output_tx: UnboundedSender<TaggedEvent>,
    idx: usize,
    generation: u64,
    external_events_tx: Sender<ExternalMessage>,
    mut cancel: oneshot::Receiver<oneshot::Sender<()>>,
    mut trace: trace::Recorder,
) -> trace::Recorder {
    let mut commits: BTreeMap<ViewNumber, [u8; 32]> = BTreeMap::new();
    let mut last_view = ViewNumber::genesis();
    let _forward = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(m) = external_rx.recv().await {
            let _ = external_events_tx
                .broadcast_direct(ExternalMessage {
                    // The external channel does not carry a consensus view.
                    view_number: ViewNumber::genesis(),
                    data: m.data,
                })
                .await;
        }
    }));
    let send = |event: NodeEvent| {
        let _ = output_tx.send(TaggedEvent {
            idx,
            generation,
            event,
        });
    };

    loop {
        select! {
            i = coord.next_consensus_input() => match i {
                Ok(input) => apply_recorded(&mut coord, &mut trace, input),
                Err(err) if err.severity == Severity::Critical => break,
                Err(_) => continue,
            },
            x = &mut cancel => {
                coord.stop().await;
                if let Ok(tx) = x {
                    let _ = tx.send(());
                }
                return trace;
            }
        }

        while let Some(output) = coord.outbox_mut().pop_front() {
            if let ConsensusOutput::LeafDecided {
                leaves,
                cert1,
                cert2,
                ..
            } = &output
            {
                // Persist the decided anchor the way the application's
                // persistence layer does in production: the newest decided
                // leaf, the QC certifying it, and the cert2 finalizing it. A
                // node restarted with persistent storage resumes consensus
                // from this anchor.
                if let Some(newest) = leaves.first() {
                    if let Some(cert2) = cert2 {
                        storage
                            .insert_cert2(newest.view_number(), cert2.clone())
                            .await;
                    }
                    storage
                        .update_anchor_leaf(newest.clone(), cert1.clone())
                        .await;
                }
                for leaf in leaves {
                    let commit: [u8; 32] = leaf.commit().into();
                    let view = leaf.view_number();
                    if let Some(payload) = leaf.block_payload() {
                        send(NodeEvent::DecidedTransactions(
                            view,
                            payload
                                .transactions
                                .iter()
                                .map(Committable::commit)
                                .collect(),
                        ));
                    }
                    if let std::collections::btree_map::Entry::Vacant(e) = commits.entry(view) {
                        e.insert(commit);
                        info!(
                            node = %coord.node_id(),
                            view = %view,
                            height = %leaf.height(),
                            "decided leaf"
                        );
                    }
                }
                send(NodeEvent::Decided(commits.clone()));
            } else if let ConsensusOutput::SendTimeoutVote(vote, ..) = &output {
                let view = vote.view_number();
                debug!(node = %coord.node_id(), %view, "timeout vote");
                send(NodeEvent::TimedOut(view));
            } else if let ConsensusOutput::ViewChanged(view, epoch) = &output
                && *view > last_view
            {
                debug!(
                    node = %coord.node_id(),
                    view = %view,
                    epoch = %epoch,
                    "view changed"
                );
                last_view = *view;
            }

            if let Err(err) = coord.process_consensus_output(output)
                && err.severity == Severity::Critical
            {
                tracing::error!(%err, node = %coord.node_id(), "critical error processing output");
                return trace;
            }
        }
    }
    trace
}
