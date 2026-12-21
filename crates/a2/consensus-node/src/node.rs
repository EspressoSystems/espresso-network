//! A consensus node: consensus over its store, on the network of the validators, with the API
//! its deployment's stores and API services use.

use std::{
    collections::HashSet,
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow, bail, ensure};
use consensus_api::discovery::ServiceRecord;
use consensus_store_redb::RedbStore;
use espresso_catchup::{ParallelStateCatchup, StatePeers, api_services::ApiServices};
use espresso_genesis::Genesis;
use espresso_types::{
    BackoffParams, PubKey, SeqTypes, startup_selection_versions, startup_validators,
    traits::StateCatchup, v0_3::StakeTableError,
};
use hotshot_metrics::Metrics;
use hotshot_new_protocol::{
    consensus::{ConsensusOutput, PayloadMode},
    coordinator::{Coordinator, error::Severity},
    network::{Cliquenet, Role, message_limit},
};
use hotshot_types::{
    addr::NetAddr,
    consensus::ConsensusMetricsValue,
    data::EpochNumber,
    drb::drb_difficulty_selector,
    epoch_membership::EpochMembershipCoordinator,
    initializer::{HotShotInitializer, load_start_epoch_info},
    light_client::{DEFAULT_STAKE_TABLE_CAPACITY, StateKeyPair, StateSignKey},
    message::UpgradeLock,
    network::NetworkConfig,
    signature_key::{BLSPrivKey, BLSPubKey},
    signer::Signer,
    traits::election::Membership as _,
    upgrade_config::UpgradeConfig,
    x25519,
};
use membership::MembershipStore;
use tokio::{
    sync::{broadcast, mpsc::unbounded_channel},
    task::JoinSet,
};
use url::Url;
use versions::{NEW_PROTOCOL_VERSION, Upgrade, Version};

use crate::{
    api,
    decided_state::EspressoState,
    initializer::{initializer, restored},
    node_state::node_state,
    payloads::{self, PayloadQueue},
    state_signer::{DecidedLeaf, StateSigner},
    store::{ConsensusStore, Import},
    writer::Writer,
};

/// How many decides the state signer may fall behind before it skips the oldest.
const SIGNER_QUEUE: usize = 128;

/// How long a view may take before the node times out.
const VIEW_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the API services have to answer a catchup request before the state peers are
/// asked too.
const STATE_PEERS_DELAY: Duration = Duration::from_secs(2);

/// The version of the HTTP catchup API of the state peers.
type CatchupApiVersion = vbs::version::StaticVersion<0, 1>;

/// What a consensus node needs to run.
pub struct Config {
    pub genesis: Genesis,
    pub staking_key: BLSPrivKey,
    pub state_key: StateSignKey,
    pub x25519_key: x25519::SecretKey,
    pub l1: Vec<Url>,

    /// The file of the consensus store.
    pub store: PathBuf,

    /// Where to listen for the other consensus nodes. They dial the address the stake table
    /// gives: the genesis file's for the genesis committee, the one registered on L1 otherwise.
    pub bind: NetAddr,

    /// Where to serve the API of the deployment.
    pub api: SocketAddr,

    /// Where to serve the payload stream for the deployment's stores, if they run in other
    /// processes; one in the node's process takes the payloads from [`Local::payloads`].
    pub payloads: Option<SocketAddr>,

    /// The URL of the deployment's API service, which the node's signed record tells the other
    /// validators. The node catches up on state and payloads from it first, then from the API
    /// services of the other validators' records and those the deployment's API service starts
    /// from.
    pub api_url: Url,

    /// Nodes that serve the HTTP catchup API, asked for state too when the API services do not
    /// answer soon, for networks whose nodes do not all run API services.
    pub state_peers: Vec<Url>,

    /// How long a catchup request to a state peer may take at first.
    pub catchup_base_timeout: Duration,

    /// How many heights the decide log holds at most.
    pub decide_log_heights: u64,

    /// How many payloads the stores may leave unacknowledged before the node stops taking
    /// network input until they catch up.
    pub max_unacked_payloads: NonZeroUsize,

    /// How long a leader waits for transactions before proposing an empty block.
    pub empty_block_delay: Duration,

    /// The state relay server to send light client state signatures to, if any.
    pub relay: Option<Url>,
}

/// What a consensus node hands the parts of its deployment that run in its own process.
pub struct Local {
    /// The payloads consensus offers, for a store in the process to take without copying them.
    pub payloads: PayloadQueue,

    /// Where the node's API is served, which differs from the configured address for port 0.
    pub api: SocketAddr,
}

/// Runs a consensus node until consensus stops, which it does only on a critical error.
pub async fn run(config: Config, metrics: Box<dyn Metrics>) -> anyhow::Result<()> {
    run_with(config, metrics, |_, _| {}).await
}

/// Runs a consensus node as [`run`] does, and hands `local` what the parts of the deployment in
/// this process need, once the node's API is up.
///
/// The tasks `local` adds to the set run beside consensus, which stops when one of them does.
pub async fn run_with(
    config: Config,
    metrics: Box<dyn Metrics>,
    local: impl FnOnce(Local, &mut JoinSet<anyhow::Error>),
) -> anyhow::Result<()> {
    let Config {
        genesis,
        staking_key,
        state_key,
        x25519_key,
        l1,
        store,
        bind,
        api,
        payloads: payloads_addr,
        api_url,
        state_peers,
        catchup_base_timeout,
        decide_log_heights,
        max_unacked_payloads,
        empty_block_delay,
        relay,
    } = config;
    let public_key = PubKey::from(BLSPubKey::from(&staking_key));
    let state_keys = StateKeyPair::from_sign_key(state_key);
    tracing::info!(%public_key, "starting a consensus node");
    let network_config = network_config(&genesis, &public_key)?;
    let upgrade = Upgrade::new(genesis.base_version, genesis.upgrade_version);

    let path = store.display().to_string();
    let store = Arc::new(
        RedbStore::open(&store).with_context(|| format!("opening the consensus store {path}"))?,
    );
    let (consensus_store, loaded) = ConsensusStore::open(store.clone(), async || {
        tracing::info!(%path, "starting with an empty consensus store");
        Ok(Import {
            proposals: Vec::new(),
            locked_qc: None,
            boundary_qc: None,
            acted_view: None,
            restart_view: None,
            upgrade_cert: None,
            state_cert: None,
            pending_state_certs: Vec::new(),
            anchor: None,
        })
    })
    .await?;
    let membership_store = MembershipStore::kv(store);

    let records = consensus_store.clone();
    let api_services = Arc::new(ApiServices::new(
        api_url.clone(),
        move || {
            records.api_service_urls().unwrap_or_else(|err| {
                tracing::warn!("reading the API services of the records failed: {err:#}");
                Vec::new()
            })
        },
        BackoffParams::default(),
    )?);
    let catchup: Arc<dyn StateCatchup> = api_services.clone();
    let catchup = if state_peers.is_empty() {
        catchup
    } else {
        // No provider is local, so the local timeout applies to none.
        let catchup = ParallelStateCatchup::new(&[catchup], Duration::ZERO)
            .with_fallback_delay(STATE_PEERS_DELAY)
            .with_backoff(BackoffParams::default());
        catchup.add_fallback_provider(Arc::new(StatePeers::<CatchupApiVersion>::from_urls(
            state_peers,
            BackoffParams::default(),
            catchup_base_timeout,
            &*metrics,
        )));
        Arc::new(catchup)
    };
    let state = node_state(
        &genesis,
        &network_config,
        l1,
        membership_store.clone(),
        catchup,
        &*metrics,
    )
    .await?;
    let membership = state.coordinator.clone();

    // Payloads go to the deployment's stores, which acknowledge them once durable.
    let (payloads, acks) = PayloadQueue::with_capacity(max_unacked_payloads);
    let writer = Writer::new(consensus_store.clone(), &loaded, payloads.clone(), acks)
        .with_decide_log_heights(decide_log_heights)
        .with_decided_state(Arc::new(EspressoState))
        .with_metrics(&*metrics);
    let initializer = initializer(state, upgrade, &loaded, &membership_store).await?;
    let upgrade_lock = restored_upgrade_lock(upgrade, &initializer);
    let version = running_version(&upgrade_lock);
    ensure!(
        version >= NEW_PROTOCOL_VERSION,
        "the chain runs version {version}, before the new protocol ({NEW_PROTOCOL_VERSION}), the \
         only consensus this node runs"
    );
    seed_membership(&membership, &network_config, version, &initializer).await;
    // After `seed_membership`: telling which proposals peers accept needs the DRB results.
    let restored = restored(loaded, &initializer, &membership);

    let block_sizes = genesis.block_sizes();
    let largest = *block_sizes
        .values()
        .max()
        .context("genesis sets no block size")?;
    let max_message = message_limit(largest);
    let x25519_keypair = x25519::Keypair::from(&x25519_key);
    let own_x25519 = x25519_keypair.public_key();
    let mut network = Cliquenet::create(
        format!("espresso-{}", genesis.chain_config.chain_id),
        public_key,
        x25519_keypair,
        bind,
        [],
        Some(max_message),
        upgrade_lock.clone(),
        dyn_clone::clone_box(&*metrics),
    )
    .await?;
    let upgraded_from = upgrade_lock
        .decided_upgrade_cert()
        .map(|cert| cert.data.old_version);
    connect_startup_peers(
        &mut network,
        &membership,
        &initializer,
        startup_selection_versions(version, upgraded_from),
        public_key,
        own_x25519,
    )
    .await?;

    let record = ServiceRecord {
        epoch: EpochNumber::genesis(),
        api_url,
        // A restart replaces the record sent before it, since the clock has moved on.
        sequence: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
        api_key: None,
    };
    let mut tasks = JoinSet::new();
    // Requests from other nodes outside consensus, which this node does not answer.
    let (external_tx, mut external_rx) = unbounded_channel();
    tasks.spawn(async move {
        while external_rx.recv().await.is_some() {}
        anyhow!("consensus stopped sending external messages")
    });
    let decided = relay.map(|relay| {
        let (tx, rx) = broadcast::channel(SIGNER_QUEUE);
        let signer = StateSigner::new(
            state_keys.sign_key(),
            relay,
            membership.clone(),
            genesis.epoch_height.unwrap_or_default(),
            genesis.stake_table.capacity,
        );
        tasks.spawn(async move {
            signer.run(rx).await;
            anyhow!("the state signer stopped")
        });
        tx
    });
    let config = &network_config.config;
    let coordinator = Coordinator::maker()
        .membership_coordinator(membership.clone())
        .network(network)
        .initializer(&initializer)
        .upgrade_lock(upgrade_lock)
        .signer(Signer::new(staking_key.into(), membership.clone()))
        .state_private_key(state_keys.sign_key())
        .stake_table_capacity(genesis.stake_table.capacity)
        .timeout_duration(VIEW_TIMEOUT)
        .empty_block_delay(empty_block_delay)
        .block_sizes(block_sizes)
        .storage(writer)
        .restored(restored)
        .payload_mode(PayloadMode::StoredRecovering)
        .payload_source(api_services)
        .service_record(record)
        .metrics(&*metrics)
        .consensus_metrics(ConsensusMetricsValue::new(&*metrics))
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

    let (addr, server) = api::bind(
        consensus_store,
        initializer.epoch_height(),
        api::MembershipStakeTables {
            membership,
            store: membership_store,
        },
        coordinator.client_api().clone(),
        max_message,
        api,
    )
    .with_context(|| format!("binding the API to {api}"))?;
    tracing::info!(%addr, "serving the API");
    tasks.spawn(async move {
        match server.await {
            Ok(()) => anyhow!("the API stopped"),
            Err(err) => anyhow!(err).context("serving the API"),
        }
    });
    if let Some(payloads_addr) = payloads_addr {
        let (bound, server) = payloads::server::bind(payloads_addr, payloads.clone())
            .await
            .with_context(|| format!("binding the payload stream to {payloads_addr}"))?;
        tracing::info!(addr = %bound, "serving the payload stream");
        tasks.spawn(async move { match server.await {} });
    }
    local(
        Local {
            payloads,
            api: addr,
        },
        &mut tasks,
    );
    run_coordinator(coordinator, decided, tasks).await
}

/// Drives `coordinator` until it fails critically or one of `tasks` stops, sending the newest
/// leaf of each decide to `decided`.
async fn run_coordinator(
    mut coordinator: Coordinator<SeqTypes, Writer<SeqTypes, RedbStore>>,
    decided: Option<broadcast::Sender<DecidedLeaf>>,
    mut tasks: JoinSet<anyhow::Error>,
) -> anyhow::Result<()> {
    coordinator.start();
    loop {
        while let Some(output) = coordinator.outbox_mut().pop_front() {
            if let (Some(decided), ConsensusOutput::LeafDecided { leaves, .. }) =
                (&decided, &output)
                && let Some(newest) = leaves.first()
            {
                // No receiver means the signer stopped, which `tasks` reports.
                let _ = decided.send(DecidedLeaf {
                    header: newest.block_header().clone(),
                    view: newest.view_number(),
                });
            }
            match coordinator.process_consensus_output(output) {
                Ok(_) => {},
                Err(err) if err.severity == Severity::Critical => {
                    coordinator.stop().await;
                    bail!("consensus stopped: {err}");
                },
                Err(err) => tracing::warn!(%err, "consensus output failed"),
            }
        }
        let input = tokio::select! {
            input = coordinator.next_consensus_input() => input,
            Some(stopped) = tasks.join_next() => {
                coordinator.stop().await;
                return Err(stopped.unwrap_or_else(|err| anyhow!("a task failed: {err}")));
            },
        };
        match input {
            Ok(input) => coordinator.apply_consensus(input),
            Err(err) if err.severity == Severity::Critical => {
                coordinator.stop().await;
                bail!("consensus stopped: {err}");
            },
            Err(err) => tracing::warn!(%err, "consensus input failed"),
        }
    }
}

/// The network config of the chain `genesis` starts, for the node with `key`, with what genesis
/// decides applied.
fn network_config(genesis: &Genesis, key: &PubKey) -> anyhow::Result<NetworkConfig<SeqTypes>> {
    let mut network_config = genesis
        .network_config(key)
        .context("the genesis file has no stake table")?;
    let config = &mut network_config.config;
    if let Some(upgrade) = genesis.upgrades.get(&genesis.upgrade_version) {
        upgrade.set_hotshot_config_parameters(config);
    }
    config.epoch_height = genesis.epoch_height.unwrap_or_default();
    config.drb_difficulty = genesis.drb_difficulty.unwrap_or_default();
    config.drb_upgrade_difficulty = genesis.drb_upgrade_difficulty.unwrap_or_default();
    config.epoch_start_block = genesis.epoch_start_block.unwrap_or_default();
    config.stake_table_capacity = genesis
        .stake_table_capacity
        .unwrap_or(DEFAULT_STAKE_TABLE_CAPACITY);
    if let Some(committees) = &genesis.da_committees {
        config.da_committees = committees.clone();
    }
    Ok(network_config)
}

/// A decided certificate at or below the base is from a completed upgrade; kept, it would make
/// the lock's version fail once the target moves on.
fn restored_upgrade_lock(
    upgrade: Upgrade,
    initializer: &HotShotInitializer<SeqTypes>,
) -> UpgradeLock<SeqTypes> {
    let decided = initializer
        .decided_upgrade_certificate()
        .filter(|cert| cert.data.new_version > upgrade.base)
        .cloned();
    UpgradeLock::from_certificate(upgrade, &decided)
}

/// The version the chain runs: the decided upgrade's, or the base if none was decided.
fn running_version(upgrade_lock: &UpgradeLock<SeqTypes>) -> Version {
    upgrade_lock
        .decided_upgrade_cert()
        .map(|cert| cert.data.new_version)
        .unwrap_or(upgrade_lock.upgrade().base)
}

/// Gives membership the DRB difficulty, the DA committees the chain runs by now, and the DRB
/// results the store holds.
async fn seed_membership(
    membership: &EpochMembershipCoordinator<SeqTypes>,
    network_config: &NetworkConfig<SeqTypes>,
    version: Version,
    initializer: &HotShotInitializer<SeqTypes>,
) {
    let config = &network_config.config;
    membership.set_drb_difficulty_selector(drb_difficulty_selector(config));
    for committee in &config.da_committees {
        if version >= committee.start_version {
            membership
                .membership()
                .add_da_committee(committee.start_epoch.into(), committee.committee.clone());
        }
    }
    load_start_epoch_info(membership, initializer.start_epoch_info()).await;
}

/// Dials the stake tables around the anchor's epoch, and the validators active on L1 now that
/// those do not hold.
///
/// The validators on L1 are selected at each of `versions` and named by the keys of that
/// selection's scheme. The node itself, `own_key` and whatever validator has `own_x25519`, is
/// not dialed under any name.
async fn connect_startup_peers(
    network: &mut Cliquenet<SeqTypes>,
    membership: &EpochMembershipCoordinator<SeqTypes>,
    initializer: &HotShotInitializer<SeqTypes>,
    versions: Vec<Version>,
    own_key: PubKey,
    own_x25519: x25519::PublicKey,
) -> anyhow::Result<()> {
    let anchor_epoch = initializer
        .anchor_leaf()
        .epoch(initializer.epoch_height())
        .unwrap_or_else(EpochNumber::genesis);
    if let Err(err) = network.apply_epoch(anchor_epoch, membership) {
        tracing::warn!(%anchor_epoch, %err, "cannot dial the anchor's stake tables");
    }
    let state = initializer.instance_state();
    if state.chain_config.stake_table_contract.is_none() {
        return Ok(());
    }
    let l1_block = state
        .l1_client
        .finalized_number_within_wait()
        .await
        .context("reading the finalized L1 block")?;
    let mut selections = Vec::new();
    for version in versions {
        match membership
            .membership()
            .fetcher()
            .validator_set_at(l1_block, version)
            .await
        {
            Ok(set) => selections.push((version, set)),
            // A stake table without a valid validator leaves nothing to dial.
            Err(err)
                if matches!(
                    err.downcast_ref::<StakeTableError>(),
                    Some(StakeTableError::NoValidValidators)
                ) => {},
            Err(err) => return Err(err.context("reading the validators active on L1")),
        }
    }
    let validators = startup_validators(
        selections
            .iter()
            .map(|(version, set)| (*version, set.active_validators())),
        Some(&own_x25519),
    );
    let held: HashSet<PubKey> = network.sender().peer_keys();
    let targets = validators
        .into_iter()
        .filter_map(|(key, x25519, addr)| {
            let (x25519, addr) = (x25519?, addr?);
            (key != own_key && !held.contains(&key)).then(|| (key, (x25519.into(), addr)))
        })
        .collect();
    network
        .add_peers(Role::Active, targets)
        .context("dialing the validators active on L1")
}
