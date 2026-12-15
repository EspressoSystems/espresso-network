//! An API service: serves the v2 API, over HTTP and gRPC on one port, from its deployment's store.
//!
//! It holds no state but the store's bounds, which it follows. It reaches the store only through a
//! [`Store`], which the store services of its deployment serve, and consensus only to submit
//! transactions. A read of a height the store lacks is not found, but one of a height whose
//! payload is still on its way to the object store waits a moment for it. A stream waits at a
//! missing height until the store has it, so a client following the chain sees every height in
//! order.
//!
//! Besides the v2 services of `espresso-api`, it serves the chain service of `chain-api` over gRPC,
//! which other API services fill the gaps of their stores from, and, if given a [`Compat`], the v1
//! paths the state relay server and the light client prover read. In a network where some nodes
//! still run main's node, it can also serve what those nodes ask of a peer: the v1 catchup paths,
//! for state, and the whole network config, to start from. A
//! [`Repair`] fills the gaps of its own store from them, and with [`Certs`] a read of a
//! certificate the store lacks asks them for it.

use std::sync::Arc;

use chain_api::ChainServer;
use consensus_api::TransactionsClient;
use espresso_api::proto::{
    availability_service_server::AvailabilityServiceServer,
    catchup_service_server::CatchupServiceServer, node_service_server::NodeServiceServer,
    status_service_server::StatusServiceServer, submit_service_server::SubmitServiceServer,
};
use hotshot_metrics::Metrics;
use ops::ApiMetrics;
pub use store_api::Store;
use tokio::net::TcpListener;
use tonic::transport::Channel;
use url::Url;

mod availability;
mod catchup;
mod chain;
pub mod compat;
mod node;
pub mod ops;
mod payload;
mod payload_route;
mod reader;
pub mod repair;
mod request;
mod server;
mod status;
mod submit;

use catchup::Catchup;
pub use compat::Compat;
use reader::{Follower, Reader};
pub use repair::{Certs, Repair};

/// The services of the API, over one store and one consensus node.
pub struct ApiService {
    reader: Reader,

    /// The follower of the store's bounds, which `serve` runs.
    follower: Option<Follower>,

    /// How many blocks an epoch has, from the chain's genesis file.
    epoch_height: u64,

    /// The consensus node's API, for submissions.
    consensus: TransactionsClient<Channel>,

    /// The v1 paths, if served.
    compat: Option<Arc<Compat>>,

    /// Whether what main's nodes ask of a peer is served.
    main_nodes: bool,

    /// The certificates the store lacks, from peers, if the API asks them.
    certs: Option<Arc<Certs>>,

    /// The API services this one was configured to start from, which the API names.
    bootstrap: Vec<Url>,

    /// What the service counts, if anything reads it.
    metrics: Option<Arc<ApiMetrics>>,
}

impl ApiService {
    /// The API over `store`, for a chain whose epochs have `epoch_height` blocks, submitting
    /// transactions to the consensus node's API at `consensus`.
    pub fn new(store: Arc<dyn Store>, consensus: &Url, epoch_height: u64) -> anyhow::Result<Self> {
        let (follower, reader) = reader::follow(store);
        Ok(Self {
            reader,
            follower: Some(follower),
            epoch_height,
            consensus: submit::client(consensus)?,
            compat: None,
            main_nodes: false,
            certs: None,
            bootstrap: Vec::new(),
            metrics: None,
        })
    }

    /// Reads the certificates the store lacks from `certs`.
    pub fn with_certs(mut self, certs: Arc<Certs>) -> Self {
        self.certs = Some(certs);
        self
    }

    /// Names `bootstrap` as the API services this one starts from.
    pub fn with_bootstrap(mut self, bootstrap: Vec<Url>) -> Self {
        self.bootstrap = bootstrap;
        self
    }

    /// Keeps its metrics in `metrics`.
    pub fn with_metrics(mut self, metrics: &dyn Metrics) -> Self {
        self.metrics = Some(Arc::new(ApiMetrics::new(metrics)));
        self
    }

    /// Also serves the v1 paths of `compat`.
    pub fn with_compat(mut self, compat: Compat) -> Self {
        self.compat = Some(Arc::new(compat));
        self
    }

    /// Also serves what main's nodes ask of a peer, for a network where some still run main's node.
    ///
    /// These are the v1 catchup paths, which they ask for state when they list this service among
    /// their state peers, and the whole network config at the v1 hotshot config path of
    /// [`Compat`], which they start from when they list it among their config peers.
    pub fn with_main_nodes(mut self) -> Self {
        self.main_nodes = true;
        self
    }

    /// Serves the API on `listener`, and follows the store, until serving fails.
    pub async fn serve(mut self, listener: TcpListener) -> anyhow::Result<()> {
        let follower = self.follower.take().expect("an API service is served once");
        let (compat, main_nodes) = (self.compat.clone(), self.main_nodes);
        let catchup = Arc::new(Catchup::new(
            self.reader.store().clone(),
            self.certs.clone(),
            self.epoch_height,
        ));
        let metrics = self.metrics.clone();
        let service = Arc::new(self);
        let mut rest = ops::routes()
            .merge(espresso_api::rest::availability_service_rest_router(
                service.clone(),
            ))
            .merge(payload_route::router(service.clone()))
            .merge(espresso_api::rest::status_service_rest_router(
                service.clone(),
            ))
            .merge(espresso_api::rest::node_service_rest_router(
                service.clone(),
            ))
            .merge(espresso_api::rest::submit_service_rest_router(
                service.clone(),
            ))
            .merge(espresso_api::rest::catchup_service_rest_router(
                catchup.clone(),
            ));
        if let Some(compat) = compat {
            rest = rest.merge(compat.router(main_nodes));
        }
        if main_nodes {
            rest = rest.merge(espresso_api::router_catchup_v1(catchup.clone()));
        }
        let mut grpc = tonic::service::Routes::builder();
        grpc.add_service(AvailabilityServiceServer::from_arc(service.clone()))
            .add_service(StatusServiceServer::from_arc(service.clone()))
            .add_service(NodeServiceServer::from_arc(service.clone()))
            .add_service(SubmitServiceServer::from_arc(service.clone()))
            .add_service(CatchupServiceServer::from_arc(catchup))
            .add_service(ChainServer::from_arc(service.clone()));
        let sampled = async {
            match &metrics {
                Some(metrics) => metrics.sample(&service.reader).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            served = server::serve(listener, rest, grpc, metrics.clone()) => served,
            never = follower.run() => match never {},
            never = sampled => match never {},
        }
    }
}

#[cfg(test)]
mod tests;
