//! The interface API services share the chain and their peers through.
//!
//! An API service serves two gRPC services to the others. A repairing API service fills the gaps
//! in its chain store from another's [`Chain`](proto::chain_server::Chain) service, a record per
//! height and payloads apart. The [`Discovery`](proto::discovery_server::Discovery) service lists
//! the API services of the validators, as the records they signed name them. See the proto files
//! in `proto/espresso/chain/v1/` for the services.

pub mod records;

/// Code generated from the proto definitions.
pub mod proto {
    tonic::include_proto!("espresso.chain.v1");
}

pub use proto::{
    chain_client::ChainClient, chain_server::ChainServer, discovery_client::DiscoveryClient,
    discovery_server::DiscoveryServer,
};
