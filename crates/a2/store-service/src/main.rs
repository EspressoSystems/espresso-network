//! A store service: serves the deployment's store to its API services, and takes its share of the
//! decide log of the deployment's consensus node into the store.
//!
//! Store services are the only processes that reach the store's database and its object store. Any
//! number of them can share one database and one object store.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, anyhow};
use clap::Parser;
use membership::MembershipStore;
use sqlx::PgPool;
use store_service::{
    LocalStore,
    chain::ChainStore,
    epochs::EpochStore,
    ingest,
    payload::{Objects, PayloadStore},
    server,
};
use tokio::{net::TcpListener, task::JoinSet, time::sleep};
use tonic::transport::{Server, server::TcpIncoming};
use tracing_subscriber::{EnvFilter, filter::LevelFilter};
use url::Url;

/// How often the store prunes.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// How often to index the stored payloads whose index was skipped or lost.
const INDEX_INTERVAL: Duration = Duration::from_secs(60);

/// The fewest heights the store keeps, however old.
///
/// The API services resume from snapshots of the chain's state some heights back, and consensus
/// nodes catch up from its recent heights. Both need the heights to still be there, also after the
/// chain or the store stood still.
const MIN_KEEP_HEIGHTS: u64 = 1024;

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

    /// Where payloads from the decide log wait, durable, until they are uploaded.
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

    /// Uploads each payload from the decide log before reporting it durable, instead of staging
    /// it.
    ///
    /// Consensus then waits for the upload before it votes. Suits a service on the consensus
    /// node's machine, where a staged copy would add nothing to the node's own.
    #[arg(
        long,
        env = "ESPRESSO_STORE_SERVICE_UPLOAD_BEFORE_ACK",
        conflicts_with = "payload_dir"
    )]
    upload_before_ack: bool,

    /// The address of the consensus node's API, to take a share of its decide log and its payloads
    /// from.
    ///
    /// Without it the service only serves the store.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_CONSENSUS_API")]
    consensus_api: Option<SocketAddr>,

    /// How long to keep heights and payloads, such as `30days` or `12h`.
    ///
    /// Older ones are deleted, but never the newest heights. Keeps everything if unset.
    #[arg(long, env = "ESPRESSO_STORE_SERVICE_RETENTION")]
    retention: Option<humantime::Duration>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    init_logging();
    let pool = PgPool::connect(options.database.as_str())
        .await
        .context("connecting to the database")?;
    let chain = ChainStore::postgres(pool.clone()).await?;
    let objects = Objects::from_url(&options.payload_store, options.payload_url.clone())?;
    let mut payloads = PayloadStore::postgres(pool.clone(), chain, objects).await?;
    // The service runs as long as all of its tasks do.
    let mut tasks = JoinSet::new();
    if let Some(dir) = &options.payload_dir {
        let (staged, uploader) = payloads
            .staged(dir.clone())
            .await
            .context("staging payloads")?;
        payloads = staged;
        tasks.spawn(async move {
            uploader.run().await;
            anyhow!("the payload uploader stopped")
        });
    }
    let epochs = EpochStore::postgres(pool.clone()).await?;
    let membership = MembershipStore::postgres(pool).await?;
    let store = LocalStore::new(payloads, epochs, membership);
    let indexer = store.clone();
    tasks.spawn(async move {
        loop {
            match indexer.index_missing().await {
                Ok(0) => {},
                Ok(indexed) => tracing::info!(indexed, "indexed payloads that lacked an index"),
                Err(err) => tracing::warn!("indexing payloads that lack an index failed: {err:#}"),
            }
            sleep(INDEX_INTERVAL).await;
        }
    });
    if let Some(retention) = options.retention {
        let store = store.clone();
        tasks.spawn(async move {
            loop {
                match store.prune(retention.into(), MIN_KEEP_HEIGHTS).await {
                    Ok(0) => {},
                    Ok(expired) => tracing::info!(expired, "deleted expired payloads"),
                    Err(err) => tracing::warn!("pruning failed: {err:#}"),
                }
                sleep(PRUNE_INTERVAL).await;
            }
        });
    }
    if let Some(addr) = options.consensus_api {
        tracing::info!(%addr, "taking a share of the decide log");
        let payloads = store.clone();
        tasks.spawn(async move { ingest::payloads::run(addr, &payloads).await });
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
