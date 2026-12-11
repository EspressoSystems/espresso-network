//! Repair: fills what the store lacks of the final chain from other API services.
//!
//! Consensus sends a store service every height it decides, but a store can still lack heights,
//! from before the consensus node kept them or while it was down, and payloads or VID common data
//! that never reached it. Repair asks other API services for them over their chain service, and
//! takes only what checks against the store: an item continues the stored chain, a payload and
//! VID common data recompute the payload commitment of their header, and certificates have a
//! quorum of the stake table the store holds for their epoch. A read of a certificate the store
//! lacks asks peers for it too, through [`Certs`].
//!
//! The API services of a deployment share one store, and each repairs it. They share the work
//! through leases in the store, so a gap is filled by one of them at a time.

use std::{convert::Infallible, sync::Arc};

use store_api::Store;
use url::Url;

pub use self::{certs::Certs, gaps::GapFiller, peers::Peers};

pub(crate) mod certs;
mod gaps;
mod peers;

#[cfg(test)]
mod tests;

/// Where repair finds other API services, and how the chain's epochs are laid out.
#[derive(Clone, Debug)]
pub struct Repair {
    /// API services to ask before the store has service records, and to learn them from.
    pub bootstrap: Vec<Url>,

    /// The URL other services reach this deployment's API services at, which repair never asks.
    pub public_url: Option<Url>,

    /// How many blocks an epoch has.
    pub epoch_height: u64,
}

impl Repair {
    /// Repair of `store`, sharing the work with the other API services that repair it.
    pub fn start(self, store: Arc<dyn Store>) -> Repairing {
        let holder = format!("{:016x}", rand::random::<u64>());
        let peers = Arc::new(Peers::new(store.clone(), self.bootstrap, self.public_url));
        let certs = Arc::new(Certs::new(store.clone(), peers.clone(), self.epoch_height));
        let filler = GapFiller::new(store, peers, self.epoch_height).with_leases(holder);
        Repairing { filler, certs }
    }
}

/// Repair of a store, with the certificates of the store and its peers for the API to read.
pub struct Repairing {
    filler: GapFiller,
    certs: Arc<Certs>,
}

impl Repairing {
    pub fn certs(&self) -> Arc<Certs> {
        self.certs.clone()
    }

    /// Repairs the store for good.
    pub async fn run(self) -> Infallible {
        tracing::info!("repairing the store");
        self.filler.run().await
    }
}
