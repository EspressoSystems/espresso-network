//! The a2 consensus node: new-protocol consensus over its own store.
//!
//! [`store`] keeps what a node needs again after a restart, as tables of a
//! [`consensus_store::Store`], and [`writer`] is the single writer through which consensus
//! writes them.

pub mod store;
pub mod writer;
