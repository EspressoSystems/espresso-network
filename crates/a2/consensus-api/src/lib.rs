//! The interface between a consensus node and its API service.
//!
//! A consensus node serves two gRPC services. The [`DecideLog`](proto::decide_log_server::DecideLog)
//! shares the decided chain out among the storage instances, which connect with
//! [`DecideLogClient`]. The [`Transactions`](proto::transactions_server::Transactions) service
//! hands transactions to consensus; the API service connects with [`TransactionsClient`]. The
//! consensus node implements both. See the proto files in `proto/espresso/consensus/v1/` for the
//! services.

pub mod discovery;

/// Code generated from the proto definition.
#[allow(clippy::large_enum_variant)]
pub mod proto {
    tonic::include_proto!("espresso.consensus.v1");
}

pub use proto::{
    decide_log_client::DecideLogClient, decide_log_server::DecideLogServer,
    transactions_client::TransactionsClient, transactions_server::TransactionsServer,
};

/// The version of [`proto::Body`] described by this crate, which a consensus node announces in
/// [`proto::Start::body_format`].
///
/// It also versions the encoded table and membership of [`proto::StakeTable`], so a change to
/// any of them bumps it.
pub const BODY_FORMAT: u32 = 1;

/// How many views behind the newest decide an entry is final: consensus decides a missing view
/// only within this many views of the newest decide. A consensus node announces it in
/// [`proto::Start::finality_views`].
pub const FINALITY_VIEWS: u64 = 20;
