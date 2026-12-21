//! Runs a consensus node.

use std::{net::SocketAddr, num::NonZeroUsize, path::PathBuf, time::Duration};

use anyhow::Context;
use clap::Parser;
use consensus_node::{
    metrics,
    node::{Config, run},
    payloads::DEFAULT_CAPACITY,
    writer::DEFAULT_DECIDE_LOG_HEIGHTS,
};
use espresso_genesis::{Genesis, GenesisSource};
use espresso_keyset::{KeySet, KeySetOptions};
use hotshot_metrics::{Metrics, NoMetrics, prometheus::PrometheusMetrics};
use hotshot_types::addr::NetAddr;
use process_metrics::ProcessMetrics;
use tracing_subscriber::{EnvFilter, filter::LevelFilter};
use url::Url;

#[derive(Debug, Parser)]
struct Options {
    #[clap(flatten)]
    keys: KeySetOptions,

    /// The genesis file of the chain, a path or an HTTP URL.
    #[arg(long, env = "ESPRESSO_CONSENSUS_GENESIS_FILE")]
    genesis_file: GenesisSource,

    /// L1 RPC URLs, comma-separated.
    #[arg(long, env = "ESPRESSO_CONSENSUS_L1_PROVIDER", value_delimiter = ',')]
    l1_provider: Vec<Url>,

    /// The file of the consensus store. Its directory must exist.
    #[arg(long, env = "ESPRESSO_CONSENSUS_STORE_PATH")]
    store_path: PathBuf,

    /// Where to listen for the other consensus nodes, as `host:port`.
    #[arg(
        long,
        env = "ESPRESSO_CONSENSUS_BIND_ADDRESS",
        default_value = "0.0.0.0:9977"
    )]
    bind_address: NetAddr,

    /// Where to serve the API for the deployment's stores and API services.
    #[arg(
        long,
        env = "ESPRESSO_CONSENSUS_API_ADDRESS",
        default_value = "127.0.0.1:9978"
    )]
    api_address: SocketAddr,

    /// Where to serve the payload stream for the deployment's stores.
    #[arg(
        long,
        env = "ESPRESSO_CONSENSUS_PAYLOAD_ADDRESS",
        default_value = "127.0.0.1:9979"
    )]
    payload_address: SocketAddr,

    /// The URL of the deployment's API service, which the node's signed record tells the others.
    ///
    /// The node catches up on state and payloads from it first, then from the API services of the
    /// other validators' records and those the deployment's API service starts from.
    #[arg(long, env = "ESPRESSO_CONSENSUS_PUBLIC_API_URL")]
    public_api_url: Url,

    /// Nodes that serve the HTTP catchup API, comma-separated, asked for state too when the API
    /// services do not answer soon.
    #[arg(long, env = "ESPRESSO_CONSENSUS_STATE_PEERS", value_delimiter = ',')]
    state_peers: Vec<Url>,

    /// How long a catchup request to a state peer may take at first.
    #[arg(
        long,
        env = "ESPRESSO_CONSENSUS_CATCHUP_BASE_TIMEOUT",
        default_value = "2s",
        value_parser = humantime::parse_duration
    )]
    catchup_base_timeout: Duration,

    /// How many heights the decide log holds at most before the node drops its oldest entries.
    #[arg(long, env = "ESPRESSO_CONSENSUS_DECIDE_LOG_HEIGHTS", default_value_t = DEFAULT_DECIDE_LOG_HEIGHTS)]
    decide_log_heights: u64,

    /// How many payloads the stores may leave unacknowledged before the node stops taking
    /// network input until they catch up.
    #[arg(long, env = "ESPRESSO_CONSENSUS_MAX_UNACKED_PAYLOADS", default_value_t = DEFAULT_CAPACITY)]
    max_unacked_payloads: NonZeroUsize,

    /// How long a leader waits for transactions before proposing an empty block.
    #[arg(
        long,
        env = "ESPRESSO_CONSENSUS_EMPTY_BLOCK_DELAY",
        default_value = "1s",
        value_parser = humantime::parse_duration
    )]
    empty_block_delay: Duration,

    /// The state relay server to send light client state signatures to.
    #[arg(long, env = "ESPRESSO_CONSENSUS_STATE_RELAY_SERVER_URL")]
    state_relay_server_url: Option<Url>,

    /// Where to serve the node's metrics, in the Prometheus text format at `/metrics`. None
    /// are kept if unset.
    #[arg(long, env = "ESPRESSO_CONSENSUS_METRICS_ADDRESS")]
    metrics_address: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::parse();
    init_logging();
    let KeySet {
        staking,
        state,
        x25519,
    } = options.keys.try_into()?;
    let genesis = Genesis::load(&options.genesis_file)
        .await
        .context("loading the genesis file")?;
    let config = Config {
        genesis,
        staking_key: staking,
        state_key: state,
        x25519_key: x25519,
        l1: options.l1_provider,
        store: options.store_path,
        bind: options.bind_address,
        api: options.api_address,
        payloads: Some(options.payload_address),
        api_url: options.public_api_url,
        state_peers: options.state_peers,
        catchup_base_timeout: options.catchup_base_timeout,
        decide_log_heights: options.decide_log_heights,
        max_unacked_payloads: options.max_unacked_payloads,
        empty_block_delay: options.empty_block_delay,
        relay: options.state_relay_server_url,
    };
    let Some(address) = options.metrics_address else {
        return run(config, Box::new(NoMetrics)).await;
    };
    let registry = PrometheusMetrics::default();
    tokio::spawn(ProcessMetrics::new(&registry).run());
    // Under `consensus`, as espresso-node exports the same metrics.
    let node_metrics = registry.subgroup("consensus".into());
    tokio::select! {
        ran = run(config, node_metrics) => ran,
        served = metrics::serve(address, registry) => served,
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
