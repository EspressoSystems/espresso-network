//! Certificates the store lacks, from peers, checked against the stake tables the store holds.
//!
//! A height from the decide log comes with its certificates; one filled from a peer does not.
//! Repair takes the certificates a peer sends with the heights it fills, and a read of a
//! certificate the store lacks asks peers for it. Either way only those with a quorum of the
//! stake table of their epoch are taken, and nothing is taken without that stake table.
//!
//! A peer can leave out a certificate it has, and that cannot be checked. So a peer's answer never
//! makes a certificate known to be absent: only the decide log marks a height's certificates
//! known, and a read of a certificate a height may still have asks peers again.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, ensure};
use committable::Committable;
use espresso_types::{SeqTypes, validate_state_cert};
use hotshot_types::{
    PeerConfig,
    data::{BlockNumber, EpochNumber, ViewNumber},
    message::UpgradeLock,
    simple_certificate::{Certificate2, LightClientStateUpdateCertificateV2},
    stake_table::HSStakeTable,
    traits::block_contents::BlockHeader,
    utils::{epoch_from_block_number, is_epoch_root},
};
use light_client::consensus::quorum::{Quorum, StakeTable, StakeTableQuorum};
use store_api::{Item, Missing, Order::OldestFirst, Part, Parts, Store};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout},
};
use versions::Upgrade;

use crate::repair::{gaps::fetch, peers::Peers};

/// How many peers a read of a missing certificate asks at most.
const PEERS_PER_READ: usize = 3;

/// How long a read of a missing certificate waits for one peer.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How many reads ask peers at once; a read beyond them finds what the store has.
const READS_ASKING: usize = 16;

/// How long a height no asked peer had a certificate of is not asked about again.
const ABSENT_FOR: Duration = Duration::from_secs(60);

/// How many heights are remembered as having had no certificate.
const ABSENT_LIMIT: usize = 100_000;

/// Too many reads ask peers already, so this one should be tried again later.
#[derive(Debug)]
pub struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too many reads of missing certificates; try again later")
    }
}

impl std::error::Error for Busy {}

/// The certificates of the store, and those it lacks from peers.
pub struct Certs {
    store: Arc<dyn Store>,
    peers: Arc<Peers>,
    epoch_height: u64,
    pub(crate) asking: Semaphore,

    /// Heights no asked peer had a certificate of, until when they are not asked about again.
    pub(crate) absent: Mutex<BTreeMap<u64, Instant>>,
}

impl Certs {
    pub fn new(store: Arc<dyn Store>, peers: Arc<Peers>, epoch_height: u64) -> Self {
        Self {
            store,
            peers,
            epoch_height,
            asking: Semaphore::new(READS_ASKING),
            absent: Mutex::default(),
        }
    }

    /// The Certificate2 that decided the block of `height` directly, from the store, or else
    /// from peers.
    pub async fn cert2(&self, height: u64) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
        if let Some(cert2) = self.store.cert2(BlockNumber::new(height)).await? {
            return Ok(Some(cert2));
        }
        let parts = self.ask(height, |parts| parts.cert2.is_some()).await?;
        Ok(parts.and_then(|parts| parts.cert2))
    }

    /// The light client state certificate of the epoch whose root is `height`, from the store,
    /// or else from peers.
    pub async fn state_cert(
        &self,
        height: u64,
    ) -> anyhow::Result<Option<LightClientStateUpdateCertificateV2<SeqTypes>>> {
        if let Some(cert) = self.store.state_cert(BlockNumber::new(height)).await? {
            return Ok(Some(cert));
        }
        let parts = self.ask(height, |parts| parts.state_cert.is_some()).await?;
        Ok(parts.and_then(|parts| parts.state_cert))
    }

    /// The certificates of `height` from the first of a few peers that sends those `wanted`
    /// accepts, checked and stored, as is every certificate that checks of the peers asked
    /// before. None if the height's certificates are known, the store cannot check them, or no
    /// peer had them lately. Fails with [`Busy`] if too many reads ask peers already.
    async fn ask(
        &self,
        height: u64,
        wanted: impl Fn(&Parts) -> bool,
    ) -> anyhow::Result<Option<Parts>> {
        let block = BlockNumber::new(height);
        let known = self
            .store
            .missing(
                Missing::Part(Part::CertsKnown),
                block..BlockNumber::new(height + 1),
                1,
                OldestFirst,
            )
            .await?
            .is_empty();
        if known || self.absent(height) {
            return Ok(None);
        }
        let Ok(_asking) = self.asking.try_acquire() else {
            return Err(Busy.into());
        };
        let Some(item) = self.store.item(block).await? else {
            return Ok(None);
        };
        let epoch = epoch_from_block_number(height, self.epoch_height);
        let Some(table) = self.store.stake_table(EpochNumber::new(epoch)).await? else {
            return Ok(None);
        };
        let checker = Checker::new(epoch, table, self.epoch_height);
        for peer in self.peers.shuffled().into_iter().take(PEERS_PER_READ) {
            let sent = timeout(READ_TIMEOUT, fetch(&peer, height..height + 1, true)).await;
            let parts = match sent
                .context("no answer in time")
                .and_then(|records| records)
            {
                Ok(records) => match records.into_iter().next().map(|record| record.parts()) {
                    Some(Ok(parts)) => parts,
                    Some(Err(err)) => {
                        tracing::debug!(%peer, height, "a record that does not decode: {err:#}");
                        continue;
                    },
                    None => continue,
                },
                Err(err) => {
                    tracing::debug!(%peer, height, "{err:#}");
                    continue;
                },
            };
            if parts.cert2.is_none() && parts.state_cert.is_none() {
                continue;
            }
            match checker.check(&item, parts).await {
                Ok(parts) => {
                    self.store.save_parts(block, &parts).await?;
                    if wanted(&parts) {
                        return Ok(Some(parts));
                    }
                },
                Err(err) => tracing::debug!(%peer, height, "{err:#}"),
            }
        }
        self.remember_absent(height);
        Ok(None)
    }

    fn absent(&self, height: u64) -> bool {
        let absent = self.absent.lock().expect("never poisoned");
        absent
            .get(&height)
            .is_some_and(|until| *until > Instant::now())
    }

    fn remember_absent(&self, height: u64) {
        let now = Instant::now();
        let mut absent = self.absent.lock().expect("never poisoned");
        absent.retain(|_, until| *until > now);
        if absent.len() >= ABSENT_LIMIT {
            absent.pop_first();
        }
        absent.insert(height, now + ABSENT_FOR);
    }
}

/// Checks certificates against the stake table of one epoch.
pub(crate) struct Checker {
    epoch: EpochNumber,
    table: HSStakeTable<SeqTypes>,
    epoch_height: u64,
}

impl Checker {
    pub(crate) fn new(epoch: u64, table: Vec<PeerConfig<SeqTypes>>, epoch_height: u64) -> Self {
        Self {
            epoch: EpochNumber::new(epoch),
            table: HSStakeTable(table),
            epoch_height,
        }
    }

    /// The certificates of `parts`, if they check against `item`, the stored item of their
    /// height. A certificate that fails is an error, since it shows the peer that sent it faulty.
    pub(crate) async fn check(&self, item: &Item, parts: Parts) -> anyhow::Result<Parts> {
        if let Some(cert2) = &parts.cert2 {
            self.check_cert2(cert2, item).await?;
        }
        if let Some(cert) = &parts.state_cert {
            self.check_state_cert(cert, item)?;
        }
        Ok(Parts {
            cert2: parts.cert2,
            state_cert: parts.state_cert,
            ..Default::default()
        })
    }

    /// Checks that `cert2` decides the block of `item`, and has a quorum of the stake table.
    async fn check_cert2(&self, cert2: &Certificate2<SeqTypes>, item: &Item) -> anyhow::Result<()> {
        let height = item.proposal.height();
        ensure!(
            cert2.data.block_number == height && cert2.data.leaf_commit == item.proposal.commit(),
            "a Certificate2 of block {} for block {height}",
            cert2.data.block_number
        );
        ensure!(
            cert2.data.epoch == self.epoch,
            "a Certificate2 of epoch {} for a block of epoch {}",
            cert2.data.epoch,
            self.epoch
        );
        let table = Arc::new(StakeTable::from(self.table.clone()));
        StakeTableQuorum::new((table.clone(), table), self.epoch_height)
            .verify_cert2(cert2, item.proposal.block_header().version())
            .await
    }

    /// Checks that `cert` is the state certificate of `item`, an epoch root, and has the
    /// signatures of the stake table.
    fn check_state_cert(
        &self,
        cert: &LightClientStateUpdateCertificateV2<SeqTypes>,
        item: &Item,
    ) -> anyhow::Result<()> {
        let header = item.proposal.block_header();
        ensure!(
            is_epoch_root(header.height(), self.epoch_height),
            "a state certificate of block {}, which is no epoch root",
            header.height()
        );
        let state = header.get_light_client_state(ViewNumber::new(0))?;
        ensure!(
            cert.light_client_state.block_height == state.block_height
                && cert.light_client_state.block_comm_root == state.block_comm_root,
            "a state certificate of another block than {}",
            header.height()
        );
        // The block's version is the one its certificate was signed under.
        let lock = UpgradeLock::new(Upgrade::trivial(header.version()));
        validate_state_cert(cert, &self.table, self.epoch, self.epoch_height, &lock)
    }
}
