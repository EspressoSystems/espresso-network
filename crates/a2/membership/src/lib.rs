//! Membership: the stake tables, DRB results and epoch roots that consensus and repair derive from
//! the chain and L1, kept in the component's store.
//!
//! A consensus node keeps them in its consensus store, next to its safety state; an API service
//! keeps them in Postgres, next to its chain store, where its instances read them.

mod kv;
mod persistence;
mod store;

#[cfg(feature = "postgres")]
mod postgres;

pub use store::{EpochMembership, MembershipStore, RETAINED_EPOCHS, StakeEvents};
