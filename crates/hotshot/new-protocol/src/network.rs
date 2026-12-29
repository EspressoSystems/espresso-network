use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    hash::Hash,
    num::NonZeroUsize,
    sync::Arc,
};

pub use cliquenet::{Config as CliquenetConfig, NetAddr, Role};
use cliquenet::{NetworkReceiver, NetworkSender, Slot, noise::Protocol, x25519::PublicKey};
use hotshot_metrics::{Counter, CounterFamily, Gauge, GaugeFamily, Metrics};
use hotshot_types::{
    PeerConnectInfo,
    data::{EpochNumber, ViewNumber, digest_form::HasDigestForm},
    epoch_membership::EpochMembershipCoordinator,
    message::{EXTERNAL_MESSAGE_VERSION, MessageKind, UpgradeLock},
    traits::node_implementation::NodeType,
    x25519::{self, Keypair},
};
use hotshot_utils::anytrace;
use parking_lot::RwLock;
use tracing::{error, info};

use crate::message::{ConsensusMessage, Message, MessageType, Unchecked, Validated};

/// A predicate that discards inbound messages.
///
/// For tests that need to lose specific traffic rather than a whole connection.
#[cfg(any(test, feature = "testing"))]
pub type InboundFilter<T> = Box<dyn Fn(&Message<T, Unchecked>) -> bool + Send + Sync>;

pub struct Cliquenet<T: NodeType> {
    inner: Sender<T>,
    receiver: NetworkReceiver,
    #[cfg(any(test, feature = "testing"))]
    ifilter: InboundFilter<T>,
}

impl<T: NodeType> std::fmt::Debug for Cliquenet<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cliquenet")
            .field("inner", &self.inner)
            .field("receiver", &self.receiver)
            .finish_non_exhaustive()
    }
}

/// A message and the keys that the peer map binds to its transport source.
///
/// External and proposal fetch messages are bound to their transport source: whatever key
/// they name, `source_keys` holds every key the peer map has for the source. Every other
/// message names a key the source holds, and `source_keys` is that key alone. A BLS entry
/// (see [`Cliquenet::apply_epoch`]) names no consensus message but a timeout vote.
///
/// The coordinator trusts `source_keys` as the transport's word, so only this crate builds one.
#[derive(Debug, Clone)]
pub struct Inbound<T: NodeType> {
    pub(crate) message: Message<T, Unchecked>,
    pub(crate) source_keys: Vec<T::SignatureKey>,
}

impl<T: NodeType> Inbound<T> {
    /// A message whose source is known only by the key it names.
    pub(crate) fn named(message: Message<T, Unchecked>) -> Self {
        Self {
            source_keys: vec![message.sender.clone()],
            message,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sender<T: NodeType> {
    my_keys: (T::SignatureKey, PublicKey),
    sender: NetworkSender,
    shared: Arc<RwLock<Shared<T::SignatureKey>>>,
    upgrade_lock: UpgradeLock<T>,
}

#[derive(Debug)]
struct Shared<K> {
    peers: HashMap<K, PeerConnectInfo>,
    /// The keys of `peers` that are BLS entries only: no stake table of the window names a
    /// validator by them.
    bls_entries: HashSet<K>,
    epoch: EpochNumber,
}

impl<K> Shared<K> {
    /// The network parties of `removed` that no peer uses any more.
    ///
    /// A validator that rotates its signing key keeps its x25519 key, so its
    /// old and its new signing key are two peers of one network party. A peer
    /// whose address alone changed still uses its x25519 key.
    fn unused_x25519_keys(
        &self,
        removed: impl IntoIterator<Item = x25519::PublicKey>,
    ) -> Vec<PublicKey> {
        let used: HashSet<_> = self.peers.values().map(|info| info.x25519_key).collect();
        removed
            .into_iter()
            .filter(|key| !used.contains(key))
            .map(Into::into)
            .collect()
    }
}

/// The peers of one epoch, by key, and which of those keys are BLS entries.
struct EpochPeers<K> {
    infos: HashMap<K, Option<PeerConnectInfo>>,
    bls_entries: HashSet<K>,
}

impl<K> Default for EpochPeers<K> {
    fn default() -> Self {
        Self {
            infos: HashMap::new(),
            bls_entries: HashSet::new(),
        }
    }
}

impl<K: Clone + Eq + Hash> EpochPeers<K> {
    /// The stake table and DA members of `epoch`, and its BLS entries. `None` if the stake
    /// table of `epoch` is unavailable.
    fn of<T>(coord: &EpochMembershipCoordinator<T>, epoch: EpochNumber) -> Option<Self>
    where
        T: NodeType<SignatureKey = K>,
    {
        let mut infos = coord.epoch_bls_entries(epoch)?;
        let bls_entries = infos.keys().cloned().collect();
        // A key in both is a BLS key that the DA committee also lists. It keeps the connect info
        // of the validator record, unless the record has none: the DA copy may be stale.
        for (key, info) in coord.epoch_peers(epoch)? {
            match infos.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(info);
                },
                Entry::Occupied(mut slot) => {
                    if slot.get().is_none() {
                        slot.insert(info);
                    }
                },
            }
        }
        Some(Self { infos, bls_entries })
    }

    /// The BLS entries of `epochs` that none of them names a validator by.
    fn bls_entries_of<const N: usize>(epochs: [&Self; N]) -> HashSet<K> {
        let table_keys: HashSet<&K> = epochs
            .iter()
            .flat_map(|e| e.infos.keys().filter(|k| !e.bls_entries.contains(*k)))
            .collect();
        epochs
            .iter()
            .flat_map(|e| &e.bls_entries)
            .filter(|k| !table_keys.contains(k))
            .cloned()
            .collect()
    }
}

/// Lower bound of `message_limit`.
pub const MIN_MESSAGE_LIMIT: NonZeroUsize =
    NonZeroUsize::new(10 * 1024 * 1024).expect("10 MiB > 0");

/// Room above a full block for message envelopes.
const MESSAGE_HEADROOM: usize = 64 * 1024;

/// Message limit for blocks of at most `max_block_size`.
pub fn message_limit(max_block_size: u64) -> NonZeroUsize {
    let block = usize::try_from(max_block_size).unwrap_or(usize::MAX);
    let limit = block.saturating_add(MESSAGE_HEADROOM);
    NonZeroUsize::new(limit).map_or(MIN_MESSAGE_LIMIT, |n| n.max(MIN_MESSAGE_LIMIT))
}

impl<T: NodeType> Cliquenet<T> {
    #[expect(clippy::too_many_arguments)]
    pub async fn create<A, P, S>(
        name: S,
        signing_key: T::SignatureKey,
        keypair: Keypair,
        addr: A,
        parties: P,
        max_message_size: Option<NonZeroUsize>,
        upgrade_lock: UpgradeLock<T>,
        metrics: Box<dyn Metrics>,
    ) -> Result<Self, NetworkError>
    where
        A: Into<cliquenet::NetAddr>,
        P: IntoIterator<Item = (T::SignatureKey, PeerConnectInfo)>,
        S: Into<String>,
    {
        let parties: HashMap<T::SignatureKey, PeerConnectInfo> = parties.into_iter().collect();

        let cfg = cliquenet::Config::builder()
            .name(name)
            .keypair(keypair.into())
            .bind(addr.into())
            .parties(
                parties
                    .values()
                    .map(|info| (info.x25519_key.into(), info.p2p_addr.clone())),
            )
            .noise_protocols([(1.into(), Protocol::IK_25519_AesGcm_Blake2s)])
            .maybe_max_message_size(max_message_size)
            .build();

        Self::create_with_config(signing_key, upgrade_lock, cfg, parties, metrics).await
    }

    pub(crate) async fn create_with_config<P>(
        signing_key: T::SignatureKey,
        upgrade_lock: UpgradeLock<T>,
        config: cliquenet::Config,
        parties: P,
        metrics: Box<dyn Metrics>,
    ) -> Result<Self, NetworkError>
    where
        P: IntoIterator<Item = (T::SignatureKey, PeerConnectInfo)>,
    {
        let public_key = config.public_key();
        let metrics = CliquenetMetrics::new(metrics);
        let network = cliquenet::Network::create(config.with_metrics(metrics)).await?;
        let peers: HashMap<_, _> = parties.into_iter().collect();

        info!(peers = %peers.len(), "cliquenet created");

        let (send, recv) = network.split_into();

        Ok(Self {
            #[cfg(any(test, feature = "testing"))]
            ifilter: Box::new(|_| false),
            inner: Sender {
                my_keys: (signing_key, public_key),
                sender: send,
                shared: Arc::new(RwLock::new(Shared {
                    peers,
                    bls_entries: HashSet::new(),
                    epoch: EpochNumber::new(0),
                })),
                upgrade_lock,
            },
            receiver: recv,
        })
    }

    pub fn sender(&self) -> &Sender<T> {
        &self.inner
    }

    /// The epoch whose peer window is applied.
    #[cfg(test)]
    pub(crate) fn epoch(&self) -> EpochNumber {
        self.inner.shared.read().epoch
    }

    /// Discard inbound messages the predicate matches.
    #[cfg(any(test, feature = "testing"))]
    pub fn drop_inbound(&mut self, filter: InboundFilter<T>) {
        self.ifilter = filter;
    }

    pub async fn receive(&mut self) -> Result<Inbound<T>, NetworkError> {
        #[allow(clippy::never_loop)]
        loop {
            let (src, bytes) = self
                .receiver
                .receive()
                .await
                .ok_or(cliquenet::NetworkError::ChannelClosed)?;
            let msg = self.deserialize(&bytes)?;
            // Not every certificate in a message is checked against a stake table, so one that
            // cannot be is refused here, before anything reads the message.
            if msg.has_digest_form() {
                return Err(NetworkError::DigestForm { src: src.into() });
            }
            let inbound = self.inner.authenticate(src.into(), msg)?;
            #[cfg(any(test, feature = "testing"))]
            if (self.ifilter)(&inbound.message) {
                continue;
            }
            return Ok(inbound);
        }
    }

    pub async fn shutdown(&mut self) {
        if let Ok(done) = self.inner.sender.shutdown() {
            done.await
        }
    }

    pub fn gc(&mut self, v: ViewNumber) -> Result<(), NetworkError> {
        self.inner.sender.gc(Slot::new(*v))?;
        Ok(())
    }

    pub fn add_peers(
        &mut self,
        r: Role,
        ps: Vec<(T::SignatureKey, (PublicKey, NetAddr))>,
    ) -> Result<(), NetworkError> {
        let mut targets = Vec::new();
        {
            let mut shared = self.inner.shared.write();
            for (k, (x, a)) in ps {
                shared.peers.insert(
                    k,
                    PeerConnectInfo {
                        x25519_key: x.into(),
                        p2p_addr: a.clone(),
                    },
                );
                targets.push((x, a))
            }
        }
        self.inner.sender.add_peers(r, targets)?;
        Ok(())
    }

    pub fn remove_peers(&mut self, ps: Vec<&T::SignatureKey>) -> Result<(), NetworkError> {
        let targets = {
            let mut shared = self.inner.shared.write();
            let removed: Vec<_> = ps
                .into_iter()
                .filter_map(|k| shared.peers.remove(k))
                .map(|info| info.x25519_key)
                .collect();
            shared.unused_x25519_keys(removed)
        };
        self.inner.sender.remove_peers(targets)?;
        Ok(())
    }

    pub fn assign_role(&mut self, r: Role, ps: Vec<&T::SignatureKey>) -> Result<(), NetworkError> {
        let mut targets = Vec::new();
        {
            let shared = self.inner.shared.read();
            for k in ps {
                if let Some(info) = shared.peers.get(k) {
                    targets.push(info.x25519_key.into())
                }
            }
        }
        self.inner.sender.assign_peers(r, targets)?;
        Ok(())
    }

    /// Update peers on every epoch change.
    ///
    /// For any given epoch `e` we collect the validators of `e`, `e-1` and
    /// `e+1` from the stake tables and merge their connection information.
    ///
    /// We keep validators that were in `e-1` but not in `e` for one additional
    /// epoch and eagerly connect to new validators of `e+1`.
    ///
    /// A member of an SLH-DSA epoch is also listed under the BLS key of its validator record
    /// (a BLS entry), with its connect info: a node behind the switch still names itself by
    /// that key. Unless a stake table of the window names a validator by it, the key is no
    /// consensus key: it names only requests, payload fetches and timeout votes.
    pub fn apply_epoch(
        &mut self,
        epoch: EpochNumber,
        coord: &EpochMembershipCoordinator<T>,
    ) -> Result<(), NetworkError> {
        let ours = self.inner.shared.read().epoch;
        if epoch <= ours {
            info!(%epoch, %ours, "epoch already seen");
            return Ok(());
        }

        // Validators of the new epoch.
        let Some(curr) = EpochPeers::of(coord, epoch) else {
            error!(%epoch, "no stake table available");
            return Ok(());
        };

        // Validators leaving are retained as peers for one additional epoch.
        let prev = if *epoch > 0 {
            EpochPeers::of(coord, epoch - 1).unwrap_or_else(|| {
                info!(%epoch, "previous epoch's stake table unavailable");
                EpochPeers::default()
            })
        } else {
            EpochPeers::default()
        };

        // Validators joining in the next epoch are connected to early.
        let next = EpochPeers::of(coord, epoch + 1).unwrap_or_else(|| {
            info!(%epoch, "next epoch's stake table not available");
            EpochPeers::default()
        });
        let bls_entries = EpochPeers::bls_entries_of([&prev, &curr, &next]);
        let (prev_infos, curr_infos, next_infos) = (prev.infos, curr.infos, next.infos);

        // Since connection information may be updated, we need to merge them,
        // preferring the newest epoch's data, i.e. `next(curr(prev))`.
        let mut merged_infos = prev_infos.clone();
        for (k, v) in curr_infos.iter().chain(&next_infos) {
            merged_infos.insert(k.clone(), v.clone());
        }

        let wanted: HashSet<T::SignatureKey> = curr_infos
            .keys()
            .chain(next_infos.keys())
            .cloned()
            .collect();

        let retained: HashSet<T::SignatureKey> = curr_infos
            .keys()
            .chain(prev_infos.keys())
            .cloned()
            .collect();

        let mut to_add: Vec<(T::SignatureKey, PeerConnectInfo)> = Vec::new();
        let mut to_del: Vec<(T::SignatureKey, PeerConnectInfo)> = Vec::new();

        for k in &wanted {
            if let Some(Some(new_info)) = merged_infos.get(k) {
                if Some(new_info) != self.inner.shared.read().peers.get(k) {
                    info!(%epoch, peer = %k, "adding/updating network peer");
                    to_add.push((k.clone(), new_info.clone()));
                } else {
                    info!(%epoch, peer = %k, "peer unchanged");
                }
            } else {
                info!(%epoch, peer = %k, "ignoring peer without connection info");
            }
        }

        // Remove peers that have left both the current and previous epochs.
        for (k, info) in &self.inner.shared.read().peers {
            if !(retained.contains(k) || wanted.contains(k)) {
                info!(%epoch, peer = %k, "removing network peer");
                to_del.push((k.clone(), info.clone()));
            }
        }

        let del_targets = {
            let mut shared = self.inner.shared.write();
            let mut dropped: Vec<_> = to_del.iter().map(|(_, i)| i.x25519_key).collect();
            for (k, _) in &to_del {
                shared.peers.remove(k);
            }
            for (k, info) in &to_add {
                // A peer that changed its x25519 key leaves its old party behind.
                if let Some(old) = shared.peers.insert(k.clone(), info.clone()) {
                    dropped.push(old.x25519_key);
                }
            }
            shared.bls_entries = bls_entries;
            shared.unused_x25519_keys(dropped)
        };

        let add_targets: Vec<(PublicKey, NetAddr)> = to_add
            .iter()
            .map(|(_, i)| (i.x25519_key.into(), i.p2p_addr.clone()))
            .collect();

        if let Err(err) = self.inner.sender.add_peers(Role::Active, add_targets) {
            error!(%epoch, %err, "network down; could not add peers to network");
            return Err(err.into());
        }

        if let Err(err) = self.inner.sender.remove_peers(del_targets) {
            error!(%epoch, %err, "network down; could not remove peers from network");
            return Err(err.into());
        }

        info!(%epoch, peers = %self.inner.shared.read().peers.len());

        self.inner.shared.write().epoch = epoch;

        Ok(())
    }

    fn deserialize(&self, bytes: &[u8]) -> Result<Message<T, Unchecked>, NetworkError> {
        match self
            .inner
            .upgrade_lock
            .deserialize::<Message<T, Unchecked>>(bytes)
        {
            Ok((m, v)) => {
                if v == EXTERNAL_MESSAGE_VERSION && !m.is_external() {
                    let e = anytrace::warn!("received a non-external message with version 0.0");
                    return Err(NetworkError::Serialize(e));
                }
                Ok(m)
            },
            Err(primary_err) => {
                // Fallback: bytes may be a hotshot-types `Message<T>` carrying
                // an `External` payload (this is how `Leaf2Fetcher` in the
                // membership layer frames leaf-catchup requests/responses).
                // If so, surface it as `MessageType::External` so the
                // Coordinator can route it to the membership external
                // channel just like a native new-protocol external message.
                if let Ok((_v, hs_msg)) =
                    versions::decode::<hotshot_types::message::Message<T>>(bytes)
                    && let MessageKind::External(data) = hs_msg.kind
                {
                    return Ok(Message {
                        sender: hs_msg.sender,
                        message_type: MessageType::External(data),
                    });
                }
                Err(NetworkError::Serialize(primary_err))
            },
        }
    }
}

impl<T: NodeType> Sender<T> {
    /// Bind `message` to `src`, the x25519 key the transport authenticated it with.
    ///
    /// A request names its own key, and a reply names the responder's key, which a node behind
    /// the responder may not know yet. So external and proposal fetch messages are accepted from
    /// any known source, and carry every key the peer map binds to it. Every other message must
    /// name a key bound to its source, and a BLS entry only one it is granted.
    fn authenticate(
        &self,
        src: x25519::PublicKey,
        message: Message<T, Unchecked>,
    ) -> Result<Inbound<T>, NetworkError> {
        if is_bound_to_source(&message) {
            let source_keys = self.keys_of(src);
            if source_keys.is_empty() {
                return Err(NetworkError::InvalidSender { msg: None, src });
            }
            return Ok(Inbound {
                message,
                source_keys,
            });
        }
        let shared = self.shared.read();
        let key = shared
            .peers
            .get(&message.sender)
            .map(|info| info.x25519_key)
            .or_else(|| (message.sender == self.my_keys.0).then_some(self.my_keys.1.into()));
        if Some(src) != key {
            return Err(NetworkError::InvalidSender { msg: key, src });
        }
        if shared.bls_entries.contains(&message.sender) && !is_granted_to_bls_entry(&message) {
            return Err(NetworkError::BlsEntry { src });
        }
        drop(shared);
        Ok(Inbound::named(message))
    }

    /// Every key the peer map binds to `src`, and this node's own key when `src` is this node.
    fn keys_of(&self, src: x25519::PublicKey) -> Vec<T::SignatureKey> {
        let mut keys: Vec<_> = self
            .shared
            .read()
            .peers
            .iter()
            .filter(|(_, info)| info.x25519_key == src)
            .map(|(key, _)| key.clone())
            .collect();
        if src == x25519::PublicKey::from(self.my_keys.1) && !keys.contains(&self.my_keys.0) {
            keys.push(self.my_keys.0.clone());
        }
        keys
    }

    /// Keys of the peers the network holds now.
    pub fn peer_keys(&self) -> HashSet<T::SignatureKey> {
        self.shared.read().peers.keys().cloned().collect()
    }

    pub fn unicast(
        &self,
        v: ViewNumber,
        to: &T::SignatureKey,
        m: &Message<T, Validated>,
    ) -> Result<(), NetworkError> {
        let target = if *to == self.my_keys.0 {
            self.my_keys.1
        } else if let Some(info) = self.shared.read().peers.get(to) {
            info.x25519_key.into()
        } else {
            error!(peer = %to, "unicast target not found");
            return Ok(());
        };
        let bytes = self.serialize(m)?;
        self.sender.unicast(Slot::new(*v), target, bytes)?;
        Ok(())
    }

    pub fn multicast(
        &self,
        v: ViewNumber,
        to: Vec<&T::SignatureKey>,
        m: &Message<T, Validated>,
    ) -> Result<(), NetworkError> {
        let bytes = self.serialize(m)?;
        let mut targets = Vec::new();
        {
            let shared = self.shared.read();
            for t in to {
                if let Some(info) = shared.peers.get(t) {
                    targets.push(info.x25519_key.into())
                } else if *t == self.my_keys.0 {
                    targets.push(self.my_keys.1)
                } else {
                    error!(peer = %t, "multicast target not found");
                }
            }
        }
        self.sender.multicast(Slot::new(*v), targets, bytes)?;
        Ok(())
    }

    pub fn broadcast(&self, v: ViewNumber, m: &Message<T, Validated>) -> Result<(), NetworkError> {
        let bytes = self.serialize(m)?;
        self.sender.broadcast(Slot::new(*v), bytes)?;
        Ok(())
    }

    pub fn max_message_size(&self) -> NonZeroUsize {
        self.sender.config().max_message_size()
    }

    fn serialize(&self, m: &Message<T, Validated>) -> Result<Vec<u8>, NetworkError> {
        if let MessageType::External(bytes) = &m.message_type {
            return Ok(bytes.clone());
        }
        let v = self.upgrade_lock.serialize(m)?;
        Ok(v)
    }
}

/// Whether a BLS entry may name `message`: a payload fetch, or a timeout vote, which a node
/// behind the switch gets catchup evidence for. A BLS entry is no consensus key.
fn is_granted_to_bls_entry<T: NodeType>(message: &Message<T, Unchecked>) -> bool {
    matches!(
        message.message_type,
        MessageType::PayloadFetch(_)
            | MessageType::Consensus(
                ConsensusMessage::TimeoutVote(_) | ConsensusMessage::TimeoutVote3(_)
            )
    )
}

/// Whether `message` is accepted on its transport source alone: requests and replies of
/// request-response (external messages) and of proposal fetching.
fn is_bound_to_source<T: NodeType>(message: &Message<T, Unchecked>) -> bool {
    matches!(
        message.message_type,
        MessageType::External(_) | MessageType::ProposalFetch(_)
    )
}

#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    #[error("cliquenet: {0}")]
    Cliquenet(#[from] cliquenet::NetworkError),

    #[error("serialization: {0}")]
    Serialize(#[from] anytrace::Error),

    #[error("message sender {msg:?} != message source {src}")]
    InvalidSender {
        msg: Option<x25519::PublicKey>,
        src: x25519::PublicKey,
    },

    #[error("message from {src} names a BLS entry, which names only requests and timeout votes")]
    BlsEntry { src: x25519::PublicKey },

    #[error("message from {src} has a certificate in digest form, without its signatures")]
    DigestForm { src: x25519::PublicKey },
}

impl NetworkError {
    pub fn is_critical(&self) -> bool {
        matches!(
            self,
            Self::Cliquenet(
                cliquenet::NetworkError::Bind(..)
                    | cliquenet::NetworkError::ChannelClosed
                    | cliquenet::NetworkError::BudgetClosed
            )
        )
    }
}

struct CliquenetMetrics {
    metrics: Box<dyn Metrics>,
    gauges: RwLock<Gauges>,
    counters: RwLock<Counters>,
}

#[derive(Default)]
struct Gauges {
    gauges: HashMap<PublicKey, HashMap<String, Box<dyn Gauge>>>,
    family: HashMap<String, Box<dyn GaugeFamily>>,
}

#[derive(Default)]
struct Counters {
    counters: HashMap<PublicKey, HashMap<String, Box<dyn Counter>>>,
    family: HashMap<String, Box<dyn CounterFamily>>,
}

impl CliquenetMetrics {
    pub fn new(m: Box<dyn Metrics>) -> Self {
        Self {
            metrics: m.subgroup("cliquenet".to_string()),
            gauges: RwLock::new(Gauges::default()),
            counters: RwLock::new(Counters::default()),
        }
    }
}

// In here we lazily create counters and gauges based on their labels.
// If not found, we create a family using the label, e.g. "connect_attempts",
// indexed by the peer (key). Afterwards we create the actual counter or gauge,
// and update its value. On the next call, the metric would be found and
// updated right away.
impl cliquenet::Metrics for CliquenetMetrics {
    fn set(&self, key: &PublicKey, label: &str, val: usize) {
        if let Some(g) = self
            .gauges
            .read()
            .gauges
            .get(key)
            .and_then(|m| m.get(label))
        {
            return g.set(val);
        }

        let mut gauges = self.gauges.write();

        // Check again, in case a concurrent write has created the gauge:
        if let Some(g) = gauges.gauges.get(key).and_then(|m| m.get(label)) {
            return g.set(val);
        }

        let g = gauges
            .family
            .entry(label.to_string())
            .or_insert_with(|| {
                self.metrics
                    .gauge_family(label.to_string(), vec!["peer".to_string()])
            })
            .create(vec![key.to_string()]);

        gauges
            .gauges
            .entry(*key)
            .or_default()
            .entry(label.to_string())
            .or_insert(g)
            .set(val)
    }

    fn add(&self, key: &PublicKey, label: &str, val: usize) {
        if let Some(c) = self
            .counters
            .read()
            .counters
            .get(key)
            .and_then(|m| m.get(label))
        {
            return c.add(val);
        }

        let mut counters = self.counters.write();

        // Check again, in case a concurrent write has created the counter:
        if let Some(c) = counters.counters.get(key).and_then(|m| m.get(label)) {
            return c.add(val);
        }

        let c = counters
            .family
            .entry(label.to_string())
            .or_insert_with(|| {
                self.metrics
                    .counter_family(label.to_string(), vec!["peer".to_string()])
            })
            .create(vec![key.to_string()]);

        counters
            .counters
            .entry(*key)
            .or_default()
            .entry(label.to_string())
            .or_insert(c)
            .add(val)
    }

    fn del(&self, key: &PublicKey) {
        let key_string = key.to_string();

        {
            let mut gauges = self.gauges.write();
            for (label, _) in gauges.gauges.remove(key).into_iter().flatten() {
                if let Some(f) = gauges.family.get(&label) {
                    f.destroy(&[&key_string]);
                }
            }
        }

        {
            let mut counters = self.counters.write();
            for (label, _) in counters.counters.remove(key).into_iter().flatten() {
                if let Some(f) = counters.family.get(&label) {
                    f.destroy(&[&key_string]);
                }
            }
        }
    }
}
