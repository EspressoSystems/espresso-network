//! A deployment's store: the chain, its payloads and the membership in their databases.
//!
//! [`LocalStore`] is the [`Store`](store_api::Store) over a [`ChainStore`](chain::ChainStore), a
//! [`PayloadStore`](payload::PayloadStore), an [`EpochStore`](epochs::EpochStore) and a
//! [`MembershipStore`](membership::MembershipStore), and [`server`] serves a store to the API
//! services, whose [`RemoteStore`](store_api::RemoteStore)s connect to it. A store service also
//! takes its share of the decide log of the deployment's consensus node into the store; see
//! [`ingest`].

pub mod chain;
pub mod epochs;
pub mod ingest;
mod local;
pub mod payload;
mod server;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "postgres"))]
mod tmp_postgres;

pub use local::LocalStore;
pub use server::server;
