//! Pulling a certificate that a node could not assemble from votes.
//!
//! In an epoch whose certificates are withheld, a node does not broadcast a
//! certificate it obtains. It broadcasts a small notice that names it instead
//! ([`ConsensusMessage::CertificateNotice`]). A node that lacks the
//! certificate waits [`NOTICE_GRACE`] after the first notice, because its own
//! votes may still complete it. Then it asks one announcer at a time, and
//! waits [`ANSWER_TIMEOUT`] for each answer before it asks the next.
//!
//! [`ConsensusMessage::CertificateNotice`]: crate::message::ConsensusMessage::CertificateNotice

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use committable::Commitment;
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    traits::node_implementation::NodeType,
};
use rand::seq::IteratorRandom;
use tokio::{
    task::JoinSet,
    time::{Instant, sleep_until},
};
use tracing::error;

use crate::{
    consensus::Consensus,
    message::{CertificateId, CertificateKind, RequestedCertificate},
};

/// How long a node waits after the first notice of a certificate before it
/// asks for it: long enough for its own votes to complete the certificate.
pub const NOTICE_GRACE: Duration = Duration::from_millis(200);

/// How long a node waits for an asked announcer to answer before it asks the
/// next one.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

/// Whether a response answers a request this node sent to its sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Solicitation {
    /// This node asked the sender for the certificate and had no answer yet.
    Asked,
    /// Anything else: not asked, asked another peer, or already answered.
    Unasked,
}

/// The asking half of certificate pulls.
pub struct CertificateFetcher<T: NodeType> {
    public_key: T::SignatureKey,
    fetches: BTreeMap<CertificateId<T>, Fetch<T::SignatureKey>>,
    /// The leaf each announcer named first for a slot. At most one
    /// certificate of a slot is valid, so an honest node names one leaf, and
    /// a second one opens no fetch: one peer cannot open fetches without
    /// limit.
    noticed: BTreeMap<(Slot, T::SignatureKey), Commitment<Leaf2<T>>>,
    /// Every wait started and not run out yet, also those a fetch no longer
    /// waits for, which [`Self::next`] skips.
    waits: JoinSet<(CertificateId<T>, WaitId)>,
    next_wait: WaitId,
}

impl<T: NodeType> CertificateFetcher<T> {
    pub fn new(public_key: T::SignatureKey) -> Self {
        Self {
            public_key,
            fetches: BTreeMap::new(),
            noticed: BTreeMap::new(),
            waits: JoinSet::new(),
            next_wait: WaitId(0),
        }
    }

    /// `sender` announced `id`, which this node does not hold.
    ///
    /// The first notice of `id` starts its grace delay. A later notice from a
    /// new sender adds it to the peers to ask. Once [`Self::ask`] has returned
    /// `None` for `id`, a notice from a new sender makes `id` due at once. A
    /// sender's notice of another leaf than the one it named first for the
    /// same kind, view and epoch is ignored.
    pub fn notice(&mut self, id: CertificateId<T>, sender: T::SignatureKey) {
        if sender == self.public_key || !self.first_leaf_of(&id, &sender) {
            return;
        }
        let Some(fetch) = self.fetches.get_mut(&id) else {
            let wait = self.start_wait(id, NOTICE_GRACE);
            self.fetches.insert(id, Fetch::new(sender, wait));
            return;
        };
        if fetch.announcers.contains(&sender) {
            return;
        }
        fetch.announcers.insert(sender);
        if fetch.stage == Stage::Exhausted {
            self.restart_wait(&id, Duration::ZERO);
        }
    }

    /// The next fetch whose wait ran out: the grace delay after its first
    /// notice, or the wait for an answer. `None` while no wait runs.
    pub async fn next(&mut self) -> Option<CertificateId<T>> {
        loop {
            let (id, wait) = match self.waits.join_next().await? {
                Ok(ran_out) => ran_out,
                Err(err) => {
                    if err.is_panic() {
                        error!(%err, "certificate fetch wait panicked");
                    }
                    continue;
                },
            };
            if let Some(fetch) = self.fetches.get_mut(&id)
                && fetch.stage == Stage::Waiting(wait)
            {
                fetch.stage = Stage::Due;
                return Some(id);
            }
        }
    }

    /// The announcer of `id` to ask now, and starts the wait for its answer.
    ///
    /// Each announcer is asked at most once, and this node never. It is drawn
    /// at random from those not asked yet, so a peer that announces first and
    /// never answers is not always asked first. `None` once every announcer
    /// was asked.
    pub fn ask(&mut self, id: &CertificateId<T>) -> Option<T::SignatureKey> {
        let fetch = self.fetches.get_mut(id)?;
        let Some(peer) = fetch
            .announcers
            .difference(&fetch.asked)
            .choose(&mut rand::thread_rng())
            .cloned()
        else {
            fetch.stage = Stage::Exhausted;
            return None;
        };
        fetch.asked.insert(peer.clone());
        fetch.unanswered.insert(peer.clone());
        self.restart_wait(id, ANSWER_TIMEOUT);
        Some(peer)
    }

    /// Wait another [`ANSWER_TIMEOUT`] for `id` without asking anyone, because
    /// a copy of it is being checked. Does nothing for a fetch it does not have.
    pub fn postpone(&mut self, id: &CertificateId<T>) {
        if self.fetches.contains_key(id) {
            self.restart_wait(id, ANSWER_TIMEOUT);
        }
    }

    /// A response for `id` arrived from `sender`. It is [`Solicitation::Asked`]
    /// only for the first response of a peer this node asked for `id`.
    pub fn response(&mut self, id: &CertificateId<T>, sender: &T::SignatureKey) -> Solicitation {
        let answered = self
            .fetches
            .get_mut(id)
            .is_some_and(|fetch| fetch.unanswered.remove(sender));
        if answered {
            Solicitation::Asked
        } else {
            Solicitation::Unasked
        }
    }

    /// This node holds `id` now. [`Self::next`] never yields it again.
    pub fn obtained(&mut self, id: &CertificateId<T>) {
        self.fetches.remove(id);
    }

    /// Drop the fetches of views before `view`.
    pub fn gc(&mut self, view: ViewNumber) {
        self.fetches.retain(|id, _| id.view >= view);
        self.noticed.retain(|(slot, _), _| slot.view >= view);
    }

    /// Whether `id` names the leaf `sender` named first for its slot, and
    /// records it if `sender` named none yet.
    fn first_leaf_of(&mut self, id: &CertificateId<T>, sender: &T::SignatureKey) -> bool {
        *self
            .noticed
            .entry((Slot::of(id), sender.clone()))
            .or_insert(id.leaf_commit)
            == id.leaf_commit
    }

    /// Start a wait of `duration` for `id`, in place of the one it runs.
    fn restart_wait(&mut self, id: &CertificateId<T>, duration: Duration) {
        let wait = self.start_wait(*id, duration);
        if let Some(fetch) = self.fetches.get_mut(id) {
            fetch.stage = Stage::Waiting(wait);
        }
    }

    fn start_wait(&mut self, id: CertificateId<T>, duration: Duration) -> WaitId {
        let wait = self.next_wait;
        self.next_wait = WaitId(wait.0 + 1);
        let deadline = Instant::now() + duration;
        self.waits.spawn(async move {
            sleep_until(deadline).await;
            (id, wait)
        });
        wait
    }
}

/// Tells the wait a fetch runs now from the ones it replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WaitId(u64);

/// What a fetch waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The grace delay, or an answer.
    Waiting(WaitId),
    /// Nothing: its wait ran out, and the next announcer is to be asked.
    Due,
    /// A notice from a new announcer, because every one known was asked.
    Exhausted,
}

/// The kind, view and epoch of a certificate, of which at most one is valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Slot {
    kind: CertificateKind,
    view: ViewNumber,
    epoch: EpochNumber,
}

impl Slot {
    fn of<T: NodeType>(id: &CertificateId<T>) -> Self {
        Self {
            kind: id.kind,
            view: id.view,
            epoch: id.epoch,
        }
    }
}

/// One certificate this node asks for.
struct Fetch<K> {
    announcers: BTreeSet<K>,
    asked: BTreeSet<K>,
    /// The asked announcers that have not answered.
    unanswered: BTreeSet<K>,
    stage: Stage,
}

impl<K: Ord> Fetch<K> {
    fn new(announcer: K, wait: WaitId) -> Self {
        Self {
            announcers: BTreeSet::from([announcer]),
            asked: BTreeSet::new(),
            unanswered: BTreeSet::new(),
            stage: Stage::Waiting(wait),
        }
    }
}

/// The answering half of certificate pulls.
pub struct CertificateServer<T: NodeType> {
    public_key: T::SignatureKey,
    /// The certificates sent, by requester.
    served: BTreeSet<(CertificateId<T>, T::SignatureKey)>,
}

impl<T: NodeType> CertificateServer<T> {
    pub fn new(public_key: T::SignatureKey) -> Self {
        Self {
            public_key,
            served: BTreeSet::new(),
        }
    }

    /// The certificate to send `requester` for its request of `id`: the one
    /// `consensus` holds, at most once for each requester and certificate,
    /// and never to this node itself.
    ///
    /// A certificate is up to a megabyte, so a peer that asks again for one it
    /// was sent gets nothing.
    pub fn serve(
        &mut self,
        id: CertificateId<T>,
        requester: T::SignatureKey,
        consensus: &Consensus<T>,
    ) -> Option<RequestedCertificate<T>> {
        if requester == self.public_key {
            return None;
        }
        let key = (id, requester);
        if self.served.contains(&key) {
            return None;
        }
        let certificate = consensus.certificate(&id)?;
        self.served.insert(key);
        Some(certificate)
    }

    /// Forget the answers for views before `view`.
    pub fn gc(&mut self, view: ViewNumber) {
        self.served.retain(|(id, _)| id.view >= view);
    }
}
