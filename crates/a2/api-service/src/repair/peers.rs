//! The other API services repair asks: those the validators of the current epoch name in their
//! service records, or the bootstrap services until there are any.

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use consensus_api::discovery::SignedServiceRecord;
use espresso_api::proto::{GetServiceRecordsRequest, node_service_client::NodeServiceClient};
use espresso_types::SeqTypes;
use hotshot_types::data::EpochNumber;
use rand::seq::SliceRandom;
use store_api::Store;
use tokio::time::Instant;
use tonic::transport::Channel;
use url::Url;

use crate::repair::gaps::endpoint;

/// How long to wait before asking the bootstrap services again for the records of an epoch they
/// had none of.
const BOOTSTRAP_INTERVAL: Duration = Duration::from_secs(60);

/// The API services to ask, refreshed once per epoch and whenever the store's records change.
///
/// Repair refreshes them, and reads of certificates the store lacks ask them too.
pub struct Peers {
    store: Arc<dyn Store>,

    /// Asked while no records name a peer, and asked for records.
    bootstrap: Vec<Peer>,

    /// This deployment's own URL, which is never a peer.
    own: Option<Url>,

    known: Mutex<Known>,
}

/// The peers last taken, and where from.
#[derive(Default)]
struct Known {
    /// The peers the records of `epoch` name.
    peers: Vec<Peer>,
    epoch: Option<u64>,

    /// The stored records the peers were last taken from, with their epoch, so that the same
    /// records are not checked again.
    taken: Option<(u64, Vec<Bytes>)>,

    /// The epoch the bootstrap services were last asked about, and when.
    asked: Option<(u64, Instant)>,
}

/// Another API service, with a connection to it that is made when first used.
#[derive(Clone, Debug)]
pub struct Peer {
    pub url: Url,
    pub(crate) channel: Channel,
}

impl Peer {
    fn new(url: Url) -> anyhow::Result<Self> {
        let channel = endpoint(&url)?.connect_lazy();
        Ok(Self { url, channel })
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.url.fmt(f)
    }
}

impl Peers {
    /// The peers of `store`'s records, asking `bootstrap` until there are any, but never `own`.
    pub fn new(store: Arc<dyn Store>, bootstrap: Vec<Url>, own: Option<Url>) -> Self {
        let bootstrap = bootstrap
            .into_iter()
            .filter(|url| Some(url) != own.as_ref())
            .filter_map(|url| {
                Peer::new(url.clone())
                    .inspect_err(|err| tracing::warn!(%url, "a bad bootstrap URL: {err:#}"))
                    .ok()
            })
            .collect();
        Self {
            store,
            bootstrap,
            own,
            known: Mutex::default(),
        }
    }

    /// The peers in random order, so that the work spreads over them.
    pub fn shuffled(&self) -> Vec<Peer> {
        let known = self.known();
        let mut peers = match known.peers.is_empty() {
            true => self.bootstrap.clone(),
            false => known.peers.clone(),
        };
        drop(known);
        peers.shuffle(&mut rand::thread_rng());
        peers
    }

    /// Takes the peers the valid records of `epoch` name: those the store holds, or else those
    /// the first bootstrap service with any lists. Keeps the peers it has if there are none.
    ///
    /// The bootstrap services are asked once per epoch, and again every [`BOOTSTRAP_INTERVAL`]
    /// while they list none.
    pub async fn refresh(&self, epoch: u64) {
        let (taken, current, asked) = {
            let known = self.known();
            (known.taken.clone(), known.epoch, known.asked)
        };
        let stored = match self
            .store
            .service_records(Some(EpochNumber::new(epoch)))
            .await
        {
            Ok(Some((_, records))) if taken == Some((epoch, records.clone())) => return,
            Ok(Some((_, records))) => {
                let urls = self.urls(epoch, records.clone()).await;
                if !urls.is_empty() {
                    self.known().taken = Some((epoch, records));
                }
                urls
            },
            Ok(None) => Vec::new(),
            Err(err) => {
                tracing::warn!(epoch, "reading the stored records failed: {err:#}");
                Vec::new()
            },
        };
        let urls = match (stored.is_empty(), current == Some(epoch)) {
            (false, _) => stored,
            (true, true) => return,
            (true, false) => {
                let asked = asked
                    .is_some_and(|(asked, at)| asked == epoch && at.elapsed() < BOOTSTRAP_INTERVAL);
                if asked {
                    return;
                }
                self.known().asked = Some((epoch, Instant::now()));
                self.ask_bootstrap(epoch).await
            },
        };
        let mut known = self.known();
        let same = urls.iter().eq(known.peers.iter().map(|peer| &peer.url));
        if urls.is_empty() || (known.epoch == Some(epoch) && same) {
            return;
        }
        tracing::info!(epoch, peers = urls.len(), "peers of the epoch");
        let peers = urls
            .into_iter()
            .filter_map(|url| {
                let reused = known.peers.iter().chain(&self.bootstrap);
                match reused.into_iter().find(|peer| peer.url == url) {
                    Some(peer) => Some(peer.clone()),
                    None => Peer::new(url.clone())
                        .inspect_err(|err| tracing::debug!(%url, "a bad peer URL: {err:#}"))
                        .ok(),
                }
            })
            .collect();
        (known.peers, known.epoch) = (peers, Some(epoch));
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().expect("the peers are never poisoned")
    }

    /// The URLs of the encoded `records` that are valid for `epoch`, each once, but for this
    /// deployment's own.
    ///
    /// A record is valid if it is signed by a validator of the stake table the store holds for
    /// `epoch`, and is for `epoch`. Without that stake table, none is.
    pub(crate) async fn urls(&self, epoch: u64, records: Vec<Bytes>) -> Vec<Url> {
        let epoch = EpochNumber::new(epoch);
        let table = match self.store.stake_table(epoch).await {
            Ok(Some(table)) => table,
            Ok(None) => {
                tracing::debug!(%epoch, "no stake table to check the records against");
                return Vec::new();
            },
            Err(err) => {
                tracing::warn!(%epoch, "reading the stake table failed: {err:#}");
                return Vec::new();
            },
        };
        let mut urls = Vec::new();
        for encoded in records {
            let checked = SignedServiceRecord::<SeqTypes>::decode(&encoded).and_then(|signed| {
                let record = signed.verify()?;
                Ok((signed.signer, record))
            });
            let (signer, record) = match checked {
                Ok(checked) => checked,
                Err(err) => {
                    tracing::debug!(%err, "a record that does not check out");
                    continue;
                },
            };
            let staked = table
                .iter()
                .any(|peer| peer.stake_table_entry.stake_key == signer);
            if record.epoch != epoch || !staked {
                tracing::debug!(%signer, "a record of another epoch or validator");
                continue;
            }
            let url = record.api_url;
            if Some(&url) != self.own.as_ref() && !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    }

    /// The URLs of the valid records of `epoch` the first bootstrap service with any lists.
    async fn ask_bootstrap(&self, epoch: u64) -> Vec<Url> {
        for peer in &self.bootstrap {
            let mut client = NodeServiceClient::new(peer.channel.clone());
            let request = GetServiceRecordsRequest { epoch: Some(epoch) };
            match client.get_service_records(request).await {
                Ok(response) => {
                    let records = response.into_inner().records;
                    let signed = records.into_iter().map(|record| record.signed).collect();
                    let urls = self.urls(epoch, signed).await;
                    if !urls.is_empty() {
                        return urls;
                    }
                },
                Err(err) => tracing::debug!(%peer, epoch, "no records: {err:#}"),
            }
        }
        Vec::new()
    }
}
