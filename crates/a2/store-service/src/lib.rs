//! A deployment's store: the chain and the membership in their databases.
//!
//! [`LocalStore`] is the [`Store`](store_api::Store) over a [`ChainStore`](chain::ChainStore) and
//! a [`MembershipStore`](membership::MembershipStore), and [`server`] serves a store to the API
//! services, whose [`RemoteStore`](store_api::RemoteStore)s connect to it.

pub mod chain;
mod local;
mod server;
#[cfg(test)]
mod tests;

pub use local::LocalStore;
pub use server::server;
