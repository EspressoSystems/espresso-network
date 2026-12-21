//! The a2 consensus node: new-protocol consensus over its own store.
//!
//! [`store`] keeps what a node needs again after a restart, as tables of a
//! [`consensus_store::Store`], and [`writer`] is the single writer through which consensus
//! writes them. [`decide_log`] serves the decided chain to the deployment's stores, and
//! [`payloads`] the payloads of its blocks before they are decided. [`node`] runs a node:
//! consensus over the store, with the [`api`] its deployment uses.

pub mod api;
pub mod decide_log;
pub mod decided_state;
pub mod initializer;
pub mod metrics;
pub mod node;
pub mod node_state;
pub mod payloads;
pub mod state_signer;
pub mod store;
pub mod writer;
