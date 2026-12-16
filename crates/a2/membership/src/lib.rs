//! Membership: the stake tables, DRB results and epoch roots that consensus and repair derive from
//! the chain and L1, kept in the component's store.
//!
//! A consensus node keeps them in its consensus store, next to its safety state; an API service
//! keeps them in Postgres, next to its chain store, where its instances read them, or in SQLite
//! when the whole deployment runs in one process.

mod kv;
mod persistence;
mod store;

#[cfg(feature = "postgres")]
mod postgres;
#[cfg(any(feature = "postgres", feature = "sqlite"))]
mod sql;
#[cfg(feature = "sqlite")]
mod sqlite;

pub use store::{
    Checkpoint, CheckpointMoved, EpochMembership, MembershipStore, RETAINED_EPOCHS, StakeEvents,
};
