//! The interface API services share the chain through.
//!
//! A repairing API service fills the gaps in its chain store from another's
//! [`Chain`](proto::chain_server::Chain) service, a record per height; payloads come from the
//! payload route. See
//! `proto/espresso/chain/v1/chain.proto` for the service. API services find each other through the
//! service records the v2 node service lists.

pub mod records;

/// Code generated from the proto definitions.
pub mod proto {
    tonic::include_proto!("espresso.chain.v1");
}

pub use proto::{chain_client::ChainClient, chain_server::ChainServer};
