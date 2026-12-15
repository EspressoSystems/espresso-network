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
pub mod ops;
pub mod payload;
mod server;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod state;
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "postgres"))]
mod tmp_postgres;

pub use local::LocalStore;
pub use server::server;

/// `err` with its causes on one line, as `{:#}` formats an [`anyhow::Error`], for the `err` field
/// of a log record.
///
/// `%err` would format an [`anyhow::Error`] without its causes, and `?err` over several lines.
pub fn with_causes<E: std::fmt::Display + ?Sized>(err: &E) -> impl std::fmt::Display + '_ {
    struct WithCauses<'a, E: ?Sized>(&'a E);

    impl<E: std::fmt::Display + ?Sized> std::fmt::Display for WithCauses<'_, E> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{:#}", self.0)
        }
    }

    WithCauses(err)
}
