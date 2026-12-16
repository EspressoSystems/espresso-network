//! Repair: fills what the store lacks of the final chain from other API services.
//!
//! Consensus sends a store service every height it decides, but a store can still lack heights,
//! from before the consensus node kept them or while it was down, and payloads or VID common data
//! that never reached it. Repair asks other API services for them over their chain service, and
//! takes only what checks against the store: an item continues the stored chain, a payload and
//! VID common data recompute the payload commitment of their header, and certificates have a
//! quorum of the stake table the store holds for their epoch. A read of a certificate the store
//! lacks asks peers for it too, through [`Certs`]. A [`StateFollower`] keeps the state after each
//! height, which catchup serves, and a [`StakeTableBuilder`] builds the stake tables of
//! the epochs consensus sent none of, from the L1 stake-table events.
//!
//! The API services of a deployment share one store, and each repairs it. They share the work
//! through leases in the store, so a gap is filled by one of them at a time.

use std::{convert::Infallible, sync::Arc};

use store_api::Store;
use url::Url;

pub use self::{
    certs::Certs,
    gaps::GapFiller,
    peers::Peers,
    stake_tables::StakeTableBuilder,
    state::{GenesisState, StateFollower},
};

pub(crate) mod certs;
mod gaps;
mod peers;
mod stake_tables;
mod state;

#[cfg(test)]
pub(crate) mod tests;

/// Where repair finds other API services, and how the chain's epochs are laid out.
#[derive(Clone, Debug)]
pub struct Repair {
    /// API services to ask before the store has service records, and to learn them from.
    pub bootstrap: Vec<Url>,

    /// The URL other services reach this deployment's API services at, which repair never asks.
    pub public_url: Option<Url>,

    /// How many blocks an epoch has.
    pub epoch_height: u64,

    /// The first epoch, which runs on the genesis stake table as the one after it does.
    pub first_epoch: u64,

    /// The state at genesis, which a store that starts there follows the state from.
    pub genesis: GenesisState,
}

impl Repair {
    /// Repair of `store`, sharing the work with the other API services that repair it.
    pub fn start(self, store: Arc<dyn Store>) -> Repairing {
        let holder = format!("{:016x}", rand::random::<u64>());
        let peers = Arc::new(Peers::new(store.clone(), self.bootstrap, self.public_url));
        let certs = Arc::new(Certs::new(store.clone(), peers.clone(), self.epoch_height));
        let filler = GapFiller::new(store.clone(), peers.clone(), self.epoch_height)
            .with_leases(holder.clone());
        let stake_tables = StakeTableBuilder::new(
            store.clone(),
            self.epoch_height,
            self.first_epoch,
            holder.clone(),
        );
        let state = StateFollower::new(store, peers, self.genesis, holder);
        Repairing {
            filler,
            certs,
            state,
            stake_tables,
        }
    }
}

/// Repair of a store, with the certificates of the store and its peers for the API to read.
pub struct Repairing {
    filler: GapFiller,
    certs: Arc<Certs>,
    state: StateFollower,
    stake_tables: StakeTableBuilder,
}

impl Repairing {
    pub fn certs(&self) -> Arc<Certs> {
        self.certs.clone()
    }

    /// Repairs the store for good.
    pub async fn run(self) -> Infallible {
        tracing::info!("repairing the store");
        tokio::select! {
            never = self.filler.run() => never,
            never = self.state.run() => never,
            never = self.stake_tables.run() => never,
        }
    }
}
