//! A store service: serves the deployment's store to its API services, and takes its share of the
//! decide log of the deployment's consensus node into the store.
//!
//! Store services are the only processes that reach the store's database and its object store. Any
//! number of them can share one database and one object store.

use std::{
    net::SocketAddr,
    num::{NonZeroU32, NonZeroUsize},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, anyhow};
use bytesize::ByteSize;
use clap::Parser;
use hotshot_metrics::{Metrics, prometheus::PrometheusMetrics};
use membership::MembershipStore;
use sqlx::PgPool;
use store_service::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    ingest::{self, payloads::StagingLimit},
    ops::{self, StoreMetrics},
    payload::{DEFAULT_UPLOAD_STREAMS, HoldMetrics, Objects, PayloadStore, UploadMetrics},
    server,
    state::StateStore,
};
use tokio::{net::TcpListener, task::JoinSet};
use tonic::transport::{Server, server::TcpIncoming};
use tracing_subscriber::{EnvFilter, filter::LevelFilter};
use url::Url;

#[derive(Debug, Parser)]
struct Options {
    /// The address to serve on.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_ADDRESS",
        default_value = "0.0.0.0:8070"
    )]
    address: SocketAddr,

    /// The database of the store, as a Postgres URL.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_DATABASE")]
    database: Url,

    /// The object store payloads live in, as a URL such as `file:///var/payloads` or
    /// `s3://bucket/prefix`.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_PAYLOAD_STORE")]
    payload_store: Url,

    /// The URL readers fetch the payload store's objects from, if they can reach it.
    ///
    /// The store then answers a read of a large payload with where it is rather than its bytes.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_PAYLOAD_URL")]
    payload_url: Option<Url>,

    /// How many parts of payloads upload to the payload store at once, of all payloads.
    ///
    /// Each holds 8 MiB in memory while it uploads, and together they bound the bandwidth uploads
    /// take, which a host whose link consensus shares may want to keep low.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_UPLOAD_STREAMS", default_value_t = DEFAULT_UPLOAD_STREAMS)]
    upload_streams: NonZeroU32,

    /// How many threads hash payloads before the service reports them durable; rayon's global
    /// threads, one per core, if unset.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_SCAN_THREADS")]
    scan_threads: Option<NonZeroUsize>,

    /// Where payloads from the consensus node's payload stream wait, durable, until they are
    /// uploaded.
    ///
    /// It is this service's own, and must outlive restarts of the service, such as a volume of
    /// its own: a payload staged here is reported durable to consensus. Required unless
    /// `--upload-before-ack`.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_PAYLOAD_DIR",
        required_unless_present = "upload_before_ack"
    )]
    payload_dir: Option<PathBuf>,

    /// Uploads each payload from the consensus node's payload stream before reporting it durable,
    /// instead of staging it.
    ///
    /// Consensus then waits for the upload before it votes. Suits a service on the consensus
    /// node's machine, where a staged copy would add nothing to the node's own.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_UPLOAD_BEFORE_ACK",
        conflicts_with = "payload_dir"
    )]
    upload_before_ack: bool,

    /// How many bytes of staged payloads the payload directory may hold, such as `50GiB`, past
    /// which the service takes no payloads until uploads make room.
    ///
    /// The deployment's other store services take them meanwhile. Once all of them are full,
    /// consensus stops voting, as it does without a store. One payload taken below the limit may
    /// pass it. It takes payloads again once uploads bring the directory a quarter below the
    /// limit. Unbounded if unset.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_MAX_STAGED_BYTES",
        requires = "payload_dir",
        value_parser = nonzero_size
    )]
    max_staged_bytes: Option<ByteSize>,

    /// The address of the consensus node's API, to take a share of its decide log from.
    ///
    /// Without it the service only serves the store.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_CONSENSUS_API",
        requires = "consensus_payloads"
    )]
    consensus_api: Option<SocketAddr>,

    /// The address of the consensus node's payload stream, to take a share of its payloads from.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_CONSENSUS_PAYLOADS",
        requires = "consensus_api"
    )]
    consensus_payloads: Option<SocketAddr>,

    /// How long to keep heights and payloads, such as `30days` or `12h`.
    ///
    /// Older ones are deleted, but never the newest heights. Keeps everything if unset.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_RETENTION")]
    retention: Option<humantime::Duration>,

    /// Where to answer `/healthcheck`, `/version` and `/metrics` over HTTP, the metrics in the
    /// Prometheus text format. Not served if unset.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_OPS_ADDRESS")]
    ops_address: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    init_logging();
    let pool = PgPool::connect(options.database.as_str())
        .await
        .context("connecting to the database")?;
    let chain = ChainStore::postgres(pool.clone()).await?;
    let objects = Objects::from_url(&options.payload_store, options.payload_url.clone())?
        .with_upload_streams(options.upload_streams);
    let mut payloads = PayloadStore::postgres(pool.clone(), chain, objects).await?;
    if let Some(threads) = options.scan_threads {
        payloads = payloads
            .with_scan_threads(threads.get())
            .context("starting the payload scan threads")?;
    }
    let registry = PrometheusMetrics::default();
    let metrics = registry.subgroup("store".into());
    payloads = payloads.with_hold_metrics(HoldMetrics::new(&*metrics));
    // The service runs as long as all of its tasks do.
    let mut tasks = JoinSet::new();
    if let Some(dir) = &options.payload_dir {
        let (staged, uploader) = payloads
            .staged(dir.clone())
            .await
            .context("staging payloads")?;
        payloads = staged;
        let upload_metrics = UploadMetrics::new(&*metrics);
        tasks.spawn(async move {
            uploader.run(upload_metrics).await;
            anyhow!("the payload uploader stopped")
        });
    }
    let limit = options
        .max_staged_bytes
        .zip(payloads.staged_bytes())
        .map(|(max, staged)| StagingLimit {
            staged,
            max: max.as_u64(),
        });
    let staged = payloads.staged_bytes();
    let epochs = EpochStore::postgres(pool.clone()).await?;
    let membership = MembershipStore::postgres(pool.clone()).await?;
    let states = StateStore::postgres(pool).await?;
    let store = LocalStore::new(payloads, epochs, membership, states);
    if let Some(retention) = options.retention {
        let store = store.clone();
        tasks.spawn(async move { store.keep_pruned(retention.into()).await });
    }
    if let Some(address) = options.ops_address {
        let metrics = StoreMetrics::new(&*metrics, staged);
        let sampled = store.clone();
        tasks.spawn(async move { metrics.sample(&sampled).await });
        tasks.spawn(async move {
            match ops::serve(address, registry).await {
                Ok(()) => anyhow!("the operations server stopped"),
                Err(err) => err,
            }
        });
    }
    if let Some((addr, payloads_addr)) = options.consensus_api.zip(options.consensus_payloads) {
        tracing::info!(%addr, %payloads_addr, "taking a share of the decide log and the payloads");
        let payloads = store.clone();
        tasks.spawn(async move { ingest::payloads::run(payloads_addr, &payloads, limit).await });
        let ingester = store.clone();
        tasks.spawn(async move {
            ingest::run(addr, &ingester)
                .await
                .context("ingesting the decide log")
        });
    }
    let listener = TcpListener::bind(options.address)
        .await
        .with_context(|| format!("binding {}", options.address))?;
    tracing::info!(address = %options.address, "serving the store");
    let service = server(Arc::new(store));
    tasks.spawn(async move {
        // Without TCP_NODELAY a small answer waits for the client's delayed acknowledgement.
        let served = Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpIncoming::from(listener).with_nodelay(Some(true)))
            .await;
        match served {
            Ok(()) => anyhow!("the server stopped"),
            Err(err) => anyhow!(err).context("serving the store"),
        }
    });
    let stopped = tasks.join_next().await.context("no task to run")?;
    Err(stopped.unwrap_or_else(|err| anyhow!("a task failed: {err}")))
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
