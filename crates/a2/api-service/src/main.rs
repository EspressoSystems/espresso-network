//! An API service: serves the v2 API from its deployment's store.

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, anyhow};
use api_service::{ApiService, Compat, Repair, Store, ops, repair::GenesisState};
use clap::Parser;
use espresso_genesis::{Genesis, GenesisSource};
use hotshot_metrics::{Metrics, prometheus::PrometheusMetrics};
use store_api::{DEFAULT_RETRIES, RemoteStore};
use tokio::net::TcpListener;
use tracing_subscriber::{EnvFilter, filter::LevelFilter};
use url::Url;

#[derive(Debug, Parser)]
struct Options {
    /// The port to serve HTTP and gRPC on.
    #[arg(long, env = "ESPRESSO_API_SERVICE_PORT", default_value_t = 8080)]
    port: u16,

    /// The URLs of store services of the deployment, comma-separated, over which the API service
    /// spreads its requests. It reaches the store only through them.
    ///
    /// One may be a load balancer in front of several, over `https`.
    #[arg(
        long,
        env = "ESPRESSO_API_SERVICE_STORE",
        value_delimiter = ',',
        required = true
    )]
    store: Vec<Url>,

    /// How many times to repeat a request a store service did not take, each time with the next
    /// of the store services in a random order, so with a single URL with that one.
    ///
    /// A request is repeated when the store service cannot be connected to, or, unless a repeat
    /// could fail where the first attempt succeeded, when it does not answer in time.
    #[arg(long, env = "ESPRESSO_API_SERVICE_STORE_RETRIES", default_value_t = DEFAULT_RETRIES)]
    store_retries: usize,

    /// The URL of the consensus node's API, for submissions.
    #[arg(long, env = "ESPRESSO_API_SERVICE_CONSENSUS_API")]
    consensus_api: Url,

    /// The genesis file of the chain, a path or an HTTP URL, for its epochs and genesis stake
    /// table.
    #[arg(long, env = "ESPRESSO_API_SERVICE_GENESIS_FILE")]
    genesis_file: GenesisSource,

    /// Do not fill what the store lacks from other API services.
    #[arg(long, env = "ESPRESSO_API_SERVICE_NO_REPAIR")]
    no_repair: bool,

    /// API services to repair the store from until the store has the service records of the
    /// current epoch, and to learn the records from, as comma-separated URLs. The API names them,
    /// so that the deployment's consensus node starts from them too.
    #[arg(long, env = "ESPRESSO_API_SERVICE_BOOTSTRAP", value_delimiter = ',')]
    bootstrap: Vec<Url>,

    /// The URL other services reach this deployment's API services at, which repair never asks.
    #[arg(long, env = "ESPRESSO_API_SERVICE_PUBLIC_URL")]
    public_url: Option<Url>,

    /// Serves the v1 API, for clients of main's API, and what main's nodes ask of a peer: the v1
    /// catchup paths and the whole network config. For a network where some nodes still run
    /// main's node, or clients still read v1. The v1 paths the relay server and the prover read are
    /// served without it.
    #[cfg(feature = "compat")]
    #[arg(long, env = "ESPRESSO_API_SERVICE_COMPAT")]
    compat: bool,

    /// The L1 provider the v1 routes read the token's supply and the height the light client
    /// contract has finalized from. Without it, the routes that need them answer 501.
    #[cfg(feature = "compat")]
    #[arg(long, env = "ESPRESSO_API_SERVICE_L1_PROVIDER")]
    l1_provider: Option<Url>,

    /// Where to serve the service's metrics, in the Prometheus text format at `/metrics`. None
    /// are kept if unset.
    #[arg(long, env = "ESPRESSO_API_SERVICE_METRICS_ADDRESS")]
    metrics_address: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    init_logging();
    let store: Arc<dyn Store> = Arc::new(
        RemoteStore::connect(&options.store)
            .context("connecting to the store")?
            .with_retries(options.store_retries),
    );
    let listener = TcpListener::bind(("0.0.0.0", options.port))
        .await
        .with_context(|| format!("binding port {}", options.port))?;
    let genesis = Genesis::load(&options.genesis_file)
        .await
        .context("loading the genesis file")?;
    let config = genesis.unstaked_network_config()?;
    let epoch_height = config.config.epoch_height;
    let first_epoch = *genesis.first_epoch()?;
    let repair = (!options.no_repair).then(|| {
        let repair = Repair {
            bootstrap: options.bootstrap.clone(),
            public_url: options.public_url,
            epoch_height,
            first_epoch,
            genesis: GenesisState {
                fee_balances: genesis.accounts.iter().map(|(a, b)| (*a, *b)).collect(),
                chain_config: genesis.chain_config,
            },
        };
        repair.start(store.clone())
    });
    let mut api = ApiService::new(store.clone(), &options.consensus_api, epoch_height)?
        .with_bootstrap(options.bootstrap);
    let mut compat = Compat::new(store.clone(), config);
    if let Some(repair) = &repair {
        api = api.with_certs(repair.certs());
        compat = compat.with_certs(repair.certs());
    }
    let mut api = api.with_compat(compat);
    #[cfg(feature = "compat")]
    if options.compat {
        api = api.with_main_nodes().with_v1();
    }
    #[cfg(feature = "compat")]
    if let Some(l1) = options.l1_provider {
        anyhow::ensure!(
            options.compat,
            "--l1-provider is for the v1 API, which needs --compat"
        );
        api = api.with_l1_provider(l1);
    }
    let registry = options
        .metrics_address
        .map(|_| PrometheusMetrics::default());
    if let Some(registry) = &registry {
        api = api.with_metrics(&*registry.subgroup("api".into()));
    }
    let metrics = async {
        match options.metrics_address.zip(registry) {
            Some((address, registry)) => ops::serve_metrics(address, registry).await,
            None => std::future::pending().await,
        }
    };
    let repairing = async {
        match repair {
            None => std::future::pending().await,
            Some(repair) => repair.run().await,
        }
    };
    tokio::select! {
        served = api.serve(listener) => match served {
            Ok(()) => Err(anyhow!("the server stopped")),
            Err(err) => Err(err.context("serving the API")),
        },
        never = repairing => match never {},
        served = metrics => Err(served.err().unwrap_or_else(|| anyhow!("the metrics server stopped"))),
    }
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
