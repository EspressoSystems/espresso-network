//! An API service: serves the v2 API from its deployment's store.

use std::sync::Arc;

use anyhow::{Context, anyhow};
use api_service::{ApiService, Compat, Repair, Store, repair::GenesisState};
use clap::Parser;
use espresso_genesis::{Genesis, GenesisSource};
use store_api::RemoteStore;
use tokio::net::TcpListener;
use tracing_subscriber::{EnvFilter, filter::LevelFilter};
use url::Url;

#[derive(Debug, Parser)]
struct Options {
    /// The port to serve HTTP and gRPC on.
    #[arg(long, env = "ESPRESSO_API_SERVICE_PORT", default_value_t = 8080)]
    port: u16,

    /// The URL of a store service of the deployment. The API service reaches the store only
    /// through it.
    #[arg(long, env = "ESPRESSO_API_SERVICE_STORE")]
    store: Url,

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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    init_logging();
    let store: Arc<dyn Store> =
        Arc::new(RemoteStore::connect(&options.store).context("connecting to the store")?);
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
    let api = api.with_compat(compat);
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
