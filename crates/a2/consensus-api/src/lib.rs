//! The interface between a consensus node and its API service.
//!
//! A consensus node serves two gRPC services. The [`DecideLog`](proto::decide_log_server::DecideLog)
//! shares the decided chain out among the storage instances, which connect with
//! [`DecideLogClient`]. The [`Transactions`](proto::transactions_server::Transactions) service
//! hands transactions to consensus; the API service connects with [`TransactionsClient`]. The
//! consensus node implements both. See the proto files in `proto/espresso/consensus/v1/` for the
//! services. The node also sends the store services the payloads of its blocks, over the plain
//! TCP stream of [`payloads`].

pub mod discovery;
pub mod payloads;

/// Code generated from the proto definition.
#[allow(clippy::large_enum_variant)]
pub mod proto {
    tonic::include_proto!("espresso.consensus.v1");
}

pub use proto::{
    decide_log_client::DecideLogClient, decide_log_server::DecideLogServer,
    transactions_client::TransactionsClient, transactions_server::TransactionsServer,
};

/// The version of [`proto::Body`] a consensus node of this version writes and announces in
/// [`proto::Start::body_format`].
///
/// It also versions the encoded table and membership of [`proto::StakeTable`]. It changes only for
/// a change that readers of the earlier format cannot read; added fields and added types are not
/// such changes. A release that adds a format, or a field or type within one, only reads it, and a
/// later release writes it, so that a node and a store service a release apart read each other.
pub const BODY_FORMAT: u32 = 1;

/// How many views behind the newest decide an entry is final: consensus decides a missing view
/// only within this many views of the newest decide. A consensus node announces it in
/// [`proto::Start::finality_views`].
pub const FINALITY_VIEWS: u64 = 20;
