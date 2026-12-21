//! A validator node: a whole a2 deployment in one process, for a validator on one host.
//!
//! It runs the consensus node, a store over Postgres and an object store, and an API service over
//! that store. The parts talk as they do across processes, except where it saves copies: the store
//! takes each payload from the consensus node's payload queue, sharing the buffer consensus holds,
//! and keeps the newest payloads in memory, where the API service reads them; and the API service
//! reaches the store directly rather than through a store service. The store ingests the decide log
//! over the consensus node's API, which store services in other processes can use too.

use std::{
    convert::Infallible,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{NonZeroU32, NonZeroUsize},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use api_service::{ApiService, Compat, Repair, Store, repair::GenesisState};
use bytesize::ByteSize;
use clap::Parser;
use consensus_node::{
    node::{Config, Local, run_with},
    payloads::{DEFAULT_CAPACITY, PayloadQueue},
    writer::DEFAULT_DECIDE_LOG_HEIGHTS,
};
use espresso_genesis::{Genesis, GenesisSource};
use espresso_keyset::{KeySet, KeySetOptions};
use espresso_types::{NsTable, SeqTypes};
use futures::{future, stream};
use hotshot_metrics::{Metrics, NoMetrics, prometheus::PrometheusMetrics};
use hotshot_types::{addr::NetAddr, data::VidCommitment, network::NetworkConfig};
use membership::MembershipStore;
use process_metrics::ProcessMetrics;
use sqlx::PgPool;
use store_service::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    ingest::{self, payloads::StagingLimit},
    ops::{self, StoreMetrics},
    payload::{DEFAULT_UPLOAD_STREAMS, HoldMetrics, Objects, PayloadStore, UploadMetrics},
    state::StateStore,
    with_causes,
};
use tokio::{net::TcpListener, runtime::Handle, time::sleep};
use tracing_subscriber::{EnvFilter, filter::LevelFilter};
use url::Url;

/// How long to wait before taking payloads again after storing one failed.
const RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Parser)]
struct Options {
    #[clap(flatten)]
    keys: KeySetOptions,

    #[clap(flatten)]
    consensus: ConsensusOptions,

    #[clap(flatten)]
    store: StoreOptions,

    #[clap(flatten)]
    api: ApiOptions,

    /// Where to answer `/healthcheck`, `/version` and `/metrics` over HTTP, the metrics of
    /// consensus, the store and the API in the Prometheus text format. Not served if unset.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_METRICS_ADDRESS")]
    metrics_address: Option<SocketAddr>,
}

#[derive(Debug, clap::Args)]
struct ConsensusOptions {
    /// The genesis file of the chain, a path or an HTTP URL.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_GENESIS_FILE")]
    genesis_file: GenesisSource,

    /// L1 RPC URLs, comma-separated.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_L1_PROVIDER",
        value_delimiter = ','
    )]
    l1_provider: Vec<Url>,

    /// The file of the consensus store. Its directory must exist.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_CONSENSUS_STORE_PATH")]
    consensus_store_path: PathBuf,

    /// Where to listen for the other consensus nodes, as `host:port`.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_BIND_ADDRESS",
        default_value = "0.0.0.0:9977"
    )]
    bind_address: NetAddr,

    /// Where to serve the consensus node's API, which the store ingests the decide log from, and
    /// store services and API services in other processes can use.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_CONSENSUS_API_ADDRESS",
        default_value = "127.0.0.1:9978"
    )]
    consensus_api_address: SocketAddr,

    /// The URL other services reach the API served on `--api-port` at, which the node's signed
    /// record tells the other validators, and which repair never asks.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_PUBLIC_API_URL")]
    public_api_url: Url,

    /// Nodes that serve the HTTP catchup API, comma-separated, asked for state too when the API
    /// services do not answer soon.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_STATE_PEERS",
        value_delimiter = ','
    )]
    state_peers: Vec<Url>,

    /// How long a catchup request to a state peer may take at first.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_CATCHUP_BASE_TIMEOUT",
        default_value = "2s",
        value_parser = humantime::parse_duration
    )]
    catchup_base_timeout: Duration,

    /// How many heights the decide log holds at most before the node drops its oldest entries.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_DECIDE_LOG_HEIGHTS", default_value_t = DEFAULT_DECIDE_LOG_HEIGHTS)]
    decide_log_heights: u64,

    /// How many payloads the stores may leave unacknowledged before the node stops taking
    /// network input until they catch up.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_MAX_UNACKED_PAYLOADS", default_value_t = DEFAULT_CAPACITY)]
    max_unacked_payloads: NonZeroUsize,

    /// How long a leader waits for transactions before proposing an empty block.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_EMPTY_BLOCK_DELAY",
        default_value = "1s",
        value_parser = humantime::parse_duration
    )]
    empty_block_delay: Duration,

    /// The state relay server to send light client state signatures to.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_STATE_RELAY_SERVER_URL")]
    state_relay_server_url: Option<Url>,
}

#[derive(Debug, clap::Args)]
struct StoreOptions {
    /// The database of the store: a Postgres URL, or a SQLite file as `sqlite:///path/store.db`,
    /// created if it does not exist.
    ///
    /// Only this node may use a SQLite database; store services in other processes need the
    /// store in Postgres.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_DATABASE")]
    database: Url,

    /// The object store payloads live in, as a URL such as `file:///var/payloads` or
    /// `s3://bucket/prefix`.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_PAYLOAD_STORE")]
    payload_store: Url,

    /// The URL readers fetch the payload store's objects from, if they can reach it.
    ///
    /// The API then answers a read of a large payload it no longer keeps in memory with where it
    /// is rather than its bytes.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_PAYLOAD_URL")]
    payload_url: Option<Url>,

    /// How many parts of payloads upload to the payload store at once, of all payloads.
    ///
    /// Each holds 8 MiB in memory while it uploads, and together they bound the bandwidth uploads
    /// take from the link consensus uses.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_UPLOAD_STREAMS", default_value_t = DEFAULT_UPLOAD_STREAMS)]
    upload_streams: NonZeroU32,

    /// How many threads hash payloads before the store reports them durable; half the cores if
    /// unset.
    ///
    /// Consensus waits for the hashing before it votes, and shares the cores with it.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_SCAN_THREADS")]
    scan_threads: Option<NonZeroUsize>,

    /// Where payloads wait, durable, until they are uploaded.
    ///
    /// It must outlive restarts of the node: a payload staged here is reported durable to
    /// consensus. Required unless `--upload-before-ack`.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_PAYLOAD_DIR",
        required_unless_present = "upload_before_ack"
    )]
    payload_dir: Option<PathBuf>,

    /// Uploads each payload before reporting it durable, instead of staging it.
    ///
    /// Consensus then waits for the upload before it votes.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_UPLOAD_BEFORE_ACK",
        conflicts_with = "payload_dir"
    )]
    upload_before_ack: bool,

    /// How many bytes of staged payloads the payload directory may hold, such as `50GiB`, past
    /// which the node takes no payloads until uploads make room.
    ///
    /// Store services in other processes take them meanwhile, if any; otherwise consensus stops
    /// voting. One payload taken below the limit may pass it. It takes payloads again once uploads
    /// bring the directory a quarter below the limit. Unbounded if unset.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_MAX_STAGED_BYTES",
        requires = "payload_dir",
        value_parser = nonzero_size
    )]
    max_staged_bytes: Option<ByteSize>,

    /// How many bytes of the newest payloads to keep in memory, such as `1GiB`, for the API to
    /// serve without reading them back. A payload larger than this is not kept.
    #[arg(
        long,
        env = "ESPRESSO_VALIDATOR_NODE_RECENT_PAYLOADS",
        default_value = "1GiB"
    )]
    recent_payloads: ByteSize,

    /// How long to keep heights and payloads, such as `30days` or `12h`.
    ///
    /// Older ones are deleted, but never the newest heights. Keeps everything if unset.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_RETENTION")]
    retention: Option<humantime::Duration>,
}

#[derive(Debug, clap::Args)]
struct ApiOptions {
    /// The port to serve the API on, HTTP and gRPC.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_API_PORT", default_value_t = 8080)]
    api_port: u16,

    /// Do not fill what the store lacks from other API services.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_NO_REPAIR")]
    no_repair: bool,

    /// API services to repair the store from until the store has the service records of the
    /// current epoch, and to learn the records from, as comma-separated URLs. Consensus catches up
    /// from them too.
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_BOOTSTRAP", value_delimiter = ',')]
    bootstrap: Vec<Url>,

    /// Serves the v1 API, for clients of main's API, and what main's nodes ask of a peer: the v1
    /// catchup paths and the whole network config. For a network where some nodes still run
    /// main's node, or clients still read v1. The v1 paths the relay server and the prover read are
    /// served without it.
    #[cfg(feature = "compat")]
    #[arg(long, env = "ESPRESSO_VALIDATOR_NODE_COMPAT")]
    compat: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Options {
        keys,
        consensus,
        store,
        api,
        metrics_address,
    } = Options::parse();
    init_logging();
    let KeySet {
        staking,
        state,
        x25519,
    } = keys.try_into()?;
    let genesis = Genesis::load(&consensus.genesis_file)
        .await
        .context("loading the genesis file")?;
    let network = genesis.unstaked_network_config()?;
    let repair = (!api.no_repair)
        .then(|| {
            anyhow::Ok(Repair {
                bootstrap: api.bootstrap.clone(),
                public_url: Some(consensus.public_api_url.clone()),
                epoch_height: network.config.epoch_height,
                first_epoch: *genesis.first_epoch()?,
                genesis: GenesisState {
                    fee_balances: genesis.accounts.iter().map(|(a, b)| (*a, *b)).collect(),
                    chain_config: genesis.chain_config,
                },
            })
        })
        .transpose()?;
    let registry = metrics_address.map(|_| PrometheusMetrics::default());
    if let Some(registry) = &registry {
        // On the runtime consensus runs on, whose workers the tokio metrics then describe.
        tokio::spawn(ProcessMetrics::new(registry).run());
    }

    // The store and the API run apart from consensus, which they would otherwise hold up whenever
    // they keep every worker busy. Their connections and sockets are opened on their own runtime,
    // whose driver then serves them.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("validator-node-store")
        .enable_all()
        .build()
        .context("starting the runtime of the store and the API")?;
    let handle = runtime.handle().clone();
    let hold_metrics = match &registry {
        Some(registry) => HoldMetrics::new(&*registry.subgroup("store".into())),
        None => HoldMetrics::new(&NoMetrics),
    };
    let opened = handle.spawn(async move {
        let objects = Objects::from_url(&store.payload_store, store.payload_url)?
            .with_upload_streams(store.upload_streams);
        let database = &store.database;
        let (payloads, epochs, membership, states) = match database.scheme() {
            "postgres" | "postgresql" => {
                let pool = PgPool::connect(database.as_str())
                    .await
                    .context("connecting to the database")?;
                let chain = ChainStore::postgres(pool.clone()).await?;
                (
                    PayloadStore::postgres(pool.clone(), chain, objects).await?,
                    EpochStore::postgres(pool.clone()).await?,
                    MembershipStore::postgres(pool.clone()).await?,
                    StateStore::postgres(pool).await?,
                )
            },
            "sqlite" => {
                let path = Path::new(database.path());
                let pool = store_service::sqlite::pool(path)
                    .await
                    .with_context(|| format!("opening the database {}", path.display()))?;
                let chain = ChainStore::sqlite(pool.clone()).await?;
                (
                    PayloadStore::sqlite(pool.clone(), chain, objects).await?,
                    EpochStore::sqlite(pool.clone()).await?,
                    MembershipStore::sqlite(pool.clone()).await?,
                    StateStore::sqlite(pool).await?,
                )
            },
            scheme => bail!("a database URL of scheme {scheme}, neither postgres nor sqlite"),
        };
        let scan_threads = store.scan_threads.map_or_else(
            || std::thread::available_parallelism().map_or(1, |cores| cores.get().div_ceil(2)),
            NonZeroUsize::get,
        );
        let mut payloads = payloads
            .with_recent_payloads(store.recent_payloads.as_u64())
            .with_scan_threads(scan_threads)
            .context("starting the payload scan threads")?
            .with_hold_metrics(hold_metrics);
        let mut uploader = None;
        if let Some(dir) = store.payload_dir {
            let (staged, staged_uploader) =
                payloads.staged(dir).await.context("staging payloads")?;
            (payloads, uploader) = (staged, Some(staged_uploader));
        }
        let staged = payloads.staged_bytes();
        let limit = store
            .max_staged_bytes
            .zip(staged.clone())
            .map(|(max, staged)| StagingLimit {
                staged,
                max: max.as_u64(),
            });
        let local = LocalStore::new(payloads, epochs, membership, states);
        let listener = TcpListener::bind(("0.0.0.0", api.api_port))
            .await
            .with_context(|| format!("binding port {}", api.api_port))?;
        anyhow::Ok((local, uploader, limit, staged, listener))
    });
    // A runtime dropped in this async context would panic and hide the error.
    let opened = match opened.await {
        Ok(Ok(opened)) => opened,
        Ok(Err(err)) => {
            runtime.shutdown_background();
            return Err(err);
        },
        Err(err) => {
            runtime.shutdown_background();
            return Err(anyhow!("opening the store failed: {err}"));
        },
    };
    let (local_store, uploader, limit, staged, listener) = opened;

    let config = Config {
        genesis,
        staking_key: staking,
        state_key: state,
        x25519_key: x25519,
        l1: consensus.l1_provider,
        store: consensus.consensus_store_path,
        bind: consensus.bind_address,
        api: consensus.consensus_api_address,
        payloads: None,
        api_url: consensus.public_api_url,
        state_peers: consensus.state_peers,
        catchup_base_timeout: consensus.catchup_base_timeout,
        decide_log_heights: consensus.decide_log_heights,
        max_unacked_payloads: consensus.max_unacked_payloads,
        empty_block_delay: consensus.empty_block_delay,
        relay: consensus.state_relay_server_url,
    };
    // Under `consensus`, as espresso-node exports the same metrics.
    let consensus_metrics: Box<dyn Metrics> = match &registry {
        Some(registry) => registry.subgroup("consensus".into()),
        None => Box::new(NoMetrics),
    };
    let retention = store.retention;
    let ran = run_with(config, consensus_metrics, move |local, tasks| {
        let Local {
            payloads,
            api: bound,
        } = local;
        // The consensus node's API listens on every address if configured so, and is dialed on
        // this host.
        let consensus_api = match bound.ip().is_unspecified() {
            true if bound.is_ipv4() => SocketAddr::from((Ipv4Addr::LOCALHOST, bound.port())),
            true => SocketAddr::from((Ipv6Addr::LOCALHOST, bound.port())),
            false => bound,
        };
        if let Some(uploader) = uploader {
            let upload_metrics = match &registry {
                Some(registry) => UploadMetrics::new(&*registry.subgroup("store".into())),
                None => UploadMetrics::new(&NoMetrics),
            };
            tasks.spawn(on(handle.clone(), async move {
                uploader.run(upload_metrics).await;
                anyhow!("the payload uploader stopped")
            }));
        }
        if let Some(retention) = retention {
            let store = local_store.clone();
            tasks.spawn(on(handle.clone(), async move {
                store.keep_pruned(retention.into()).await
            }));
        }
        if let (Some(address), Some(registry)) = (metrics_address, registry.clone()) {
            let metrics = StoreMetrics::new(&*registry.subgroup("store".into()), staged);
            let sampled = local_store.clone();
            tasks.spawn(on(
                handle.clone(),
                async move { metrics.sample(&sampled).await },
            ));
            tasks.spawn(on(handle.clone(), async move {
                match ops::serve(address, registry).await {
                    Ok(()) => anyhow!("the operations server stopped"),
                    Err(err) => err,
                }
            }));
        }
        let store = local_store.clone();
        tasks.spawn(on(handle.clone(), async move {
            take_payloads(payloads, store, limit).await
        }));
        let store = local_store.clone();
        tasks.spawn(on(handle.clone(), async move {
            ingest::run(consensus_api, &store)
                .await
                .context("ingesting the decide log")
        }));
        let api_metrics = registry.map(|registry| registry.subgroup("api".into()));
        tasks.spawn(on(handle, async move {
            let served = serve_api(
                Arc::new(local_store),
                consensus_api,
                listener,
                network,
                repair,
                api,
                api_metrics,
            );
            match served.await {
                Ok(never) => match never {},
                Err(err) => err,
            }
        }));
    })
    .await;
    runtime.shutdown_background();
    ran
}

/// Takes the payloads consensus offers on `queue` into `store`, and acknowledges each once it is
/// durable, which lets consensus vote on its block.
///
/// While `limit` is reached it takes none, and waits for uploads to make room. A payload it fails
/// to store goes back to the queue, and it takes payloads again after [`RETRY_DELAY`].
async fn take_payloads(
    queue: PayloadQueue,
    store: LocalStore,
    mut limit: Option<StagingLimit>,
) -> anyhow::Error {
    loop {
        let mut subscription = queue.subscribe();
        let failed = loop {
            if let Some(limit) = &mut limit
                && limit.staged.now() >= limit.max
            {
                tracing::warn!(
                    "the staging area is full; taking no payloads until uploads make room"
                );
                let resume_below = limit.resume_below();
                limit.staged.below(resume_below).await;
            }
            let offer = subscription.next().await;
            let commitment = VidCommitment::V2(offer.commitment);
            let ns_table = NsTable::from_bytes_unchecked(&offer.ns_table);
            let size = offer.payload.len() as u64;
            // The buffer consensus holds, shared rather than copied.
            let chunks = stream::once(future::ready(Ok(offer.payload.clone())));
            if let Err(err) = store
                .hold_payload(&commitment, &ns_table, size, chunks)
                .await
            {
                break err;
            }
            queue.ack((offer.view, offer.commitment));
        };
        tracing::warn!(err = %with_causes(&failed), "storing a payload failed; taking it again");
        // Gives back the payload it failed to store.
        drop(subscription);
        sleep(RETRY_DELAY).await;
    }
}

/// Serves the API over `store` on `listener`, submitting transactions to the consensus node's API
/// at `consensus`, and repairs the store with `repair`, if any, until either fails.
///
/// It names the bootstrap services of `options`, and serves the v1 API and what main's nodes ask of
/// a peer if `options.compat` is set.
async fn serve_api(
    store: Arc<dyn Store>,
    consensus: SocketAddr,
    listener: TcpListener,
    network: NetworkConfig<SeqTypes>,
    repair: Option<Repair>,
    options: ApiOptions,
    metrics: Option<Box<dyn Metrics>>,
) -> anyhow::Result<Infallible> {
    let consensus = Url::parse(&format!("http://{consensus}"))?;
    let epoch_height = network.config.epoch_height;
    let repair = repair.map(|repair| repair.start(store.clone()));
    let mut api =
        ApiService::new(store.clone(), &consensus, epoch_height)?.with_bootstrap(options.bootstrap);
    let mut compat = Compat::new(store, network);
    if let Some(repair) = &repair {
        api = api.with_certs(repair.certs());
        compat = compat.with_certs(repair.certs());
    }
    let mut api = api.with_compat(compat);
    #[cfg(feature = "compat")]
    if options.compat {
        api = api.with_main_nodes().with_v1();
    }
    if let Some(metrics) = &metrics {
        api = api.with_metrics(&**metrics);
    }
    let repairing = async {
        match repair {
            None => std::future::pending().await,
            Some(repair) => repair.run().await,
        }
    };
    tokio::select! {
        served = api.serve(listener) => match served {
            Ok(()) => Err(anyhow!("the API server stopped")),
            Err(err) => Err(err.context("serving the API")),
        },
        never = repairing => match never {},
    }
}

/// Runs `task` on the runtime of `handle`, and ends when it does.
async fn on(
    handle: Handle,
    task: impl Future<Output = anyhow::Error> + Send + 'static,
) -> anyhow::Error {
    match handle.spawn(task).await {
        Ok(stopped) => stopped,
        Err(err) => anyhow!("a task failed: {err}"),
    }
}

/// A size of at least one byte, such as `50GiB`.
fn nonzero_size(value: &str) -> Result<ByteSize, String> {
    let size: ByteSize = value.parse()?;
    if size.as_u64() == 0 {
        return Err("must be more than zero".into());
    }
    Ok(size)
}

/// Logs to stdout, at the level `RUST_LOG` sets or INFO, as JSON when `RUST_LOG_FORMAT=json`.
fn init_logging() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stdout);
    if std::env::var("RUST_LOG_FORMAT").is_ok_and(|format| format == "json") {
        builder.json().init();
    } else {
        builder.init();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;
    use consensus_node::payloads::Offer;
    use consensus_store::mem::MemStore;
    use espresso_types::Payload;
    use futures::TryStreamExt;
    use hotshot_types::{
        data::{VidCommitment2, ViewNumber},
        traits::{BlockPayload, EncodeBytes},
    };
    use object_store::memory::InMemory;
    use store_api::{PayloadSource, PayloadStatus, Store};
    use tokio::time::timeout;

    use super::*;

    /// A payload consensus offers is held by the store and acknowledged, and the store serves it
    /// from the buffer consensus offered.
    #[tokio::test]
    async fn takes_offered_payloads_into_the_store() {
        let objects = Objects::new(Arc::new(InMemory::new()), "payloads", None).unwrap();
        let payloads =
            PayloadStore::memory(ChainStore::memory(), objects).with_recent_payloads(1 << 20);
        let membership = MembershipStore::kv(Arc::new(MemStore::new()));
        let store = LocalStore::new(
            payloads,
            EpochStore::memory(),
            membership,
            StateStore::memory(),
        );
        let (queue, mut acks) = PayloadQueue::new();
        tokio::spawn(take_payloads(queue.clone(), store.clone(), None));

        let commitment = VidCommitment2 {
            commit: vid::utils::blake3::Blake3Node::new([7; 32]),
        };
        let payload = Bytes::from(vec![7; 100]);
        let view = ViewNumber::new(3);
        queue.offer(Offer {
            view,
            commitment,
            ns_table: Bytes::from(Payload::empty().1.encode().to_vec()),
            payload: payload.clone(),
        });
        let acked = timeout(Duration::from_secs(10), acks.recv()).await.unwrap();
        assert_eq!(acked, Some((view, commitment)));

        let commitment = VidCommitment::V2(commitment);
        let status = store.payload_status(&commitment).await.unwrap();
        let stored = PayloadStatus {
            held: true,
            stored: true,
        };
        assert_eq!(status, stored);
        let Some(PayloadSource::Chunks(chunks)) = store.payload(&commitment, None).await.unwrap()
        else {
            panic!("the store serves the payload's bytes");
        };
        let chunks: Vec<Bytes> = chunks.try_collect().await.unwrap();
        assert_eq!(chunks, std::slice::from_ref(&payload));
        assert_eq!(chunks[0].as_ptr(), payload.as_ptr(), "the offered buffer");
    }
}
