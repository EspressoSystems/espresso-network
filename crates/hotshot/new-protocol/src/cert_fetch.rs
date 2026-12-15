use std::{collections::HashMap, future::pending, time::Duration};

use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    traits::node_implementation::NodeType,
};
use rand::seq::IteratorRandom;
use tokio::time::{Instant, sleep_until};

use crate::message::certificate::{CertificateId, CertificateKind};

/// How long a node waits, after the first hint for a certificate, before it
/// asks for it. Its own tally of the votes usually completes within this
/// time, and then it asks nobody.
///
/// A starting value, to be tuned from benchmarks.
pub const FETCH_GRACE: Duration = Duration::from_millis(150);

/// How long an asked peer has to deliver the certificate before the node
/// asks others and stops listening to that peer. It covers the way there and
/// back and the verification of the certificate.
///
/// A starting value, to be tuned from benchmarks.
pub const FETCH_RETRY: Duration = Duration::from_secs(2);

/// The most peers a node asks for one certificate at a time.
pub const MAX_ASKED: usize = 3;

/// How long a node ignores the hints of a peer that did not deliver.
///
/// Long enough that a peer that announces falsely costs a request a minute,
/// and short enough that a peer whose one answer was lost or late is heard
/// again: there may be few peers that hold a certificate.
pub const SILENCE: Duration = Duration::from_secs(60);

/// The requesting half of certificate fetching.
///
/// A peer that obtains a certificate it does not relay broadcasts a hint. A
/// node that does not hold the certificate notes who announced it and, if the
/// certificate has not come by other means when the grace period ends, asks
/// one of the announcers for it.
///
/// A hint is a claim nobody checked, so it only ever costs a request: one
/// peer is asked first, [`MAX_ASKED`] at a time once one did not deliver, and
/// a peer that did not deliver is not listened to for [`SILENCE`], whichever
/// kind of certificate it announces.
///
/// The two certificates of a view are fetched separately: they are obtained
/// at different times, and a node can lack either.
pub struct CertificateFetcher<T: NodeType> {
    /// The announced certificates this node does not hold.
    fetches: HashMap<FetchKey, Fetch<T>>,
    /// The peers that were asked for a certificate and did not deliver it,
    /// and until when their hints are ignored. Only a peer that was asked is
    /// here, so there are no more entries than peers.
    silenced: HashMap<T::SignatureKey, Instant>,
}

impl<T: NodeType> Default for CertificateFetcher<T> {
    fn default() -> Self {
        Self {
            fetches: HashMap::new(),
            silenced: HashMap::new(),
        }
    }
}

impl<T: NodeType> CertificateFetcher<T> {
    /// Note that `announcer` says it holds the certificate `id`, which this
    /// node wants. Only the first hint of a peer for a kind of certificate at
    /// a view and epoch counts.
    pub fn hint(&mut self, id: CertificateId<T>, announcer: T::SignatureKey, now: Instant) {
        if self.is_silenced(&announcer, now) {
            return;
        }
        let fetch = self
            .fetches
            .entry(FetchKey::of(&id))
            .or_insert_with(|| Fetch::starting(now + FETCH_GRACE));
        if !fetch.asked.contains_key(&announcer) {
            fetch.waiting.entry(announcer).or_insert(id);
        }
    }

    /// Completes when [`Self::requests`] has something to do. Never, while
    /// nothing is being fetched.
    pub async fn due(&self) {
        match self.next_due() {
            Some(at) => sleep_until(at).await,
            None => pending().await,
        }
    }

    /// The requests to send at `now`, as the peer to ask and what to ask for.
    ///
    /// `wanted` says whether this node still lacks the certificate of a kind
    /// at a view and epoch. A fetch of one it no longer lacks ends here, which
    /// is how a certificate that arrives in time costs no request.
    pub fn requests(
        &mut self,
        now: Instant,
        wanted: impl Fn(CertificateKind, ViewNumber, EpochNumber) -> bool,
    ) -> Vec<(T::SignatureKey, CertificateId<T>)> {
        self.fetches
            .retain(|key, _| wanted(key.kind, key.view, key.epoch));
        self.silence_overdue(now);
        let requests = self
            .fetches
            .values_mut()
            .flat_map(|fetch| fetch.ask(now))
            .collect();
        self.fetches.retain(|_, fetch| !fetch.is_idle());
        requests
    }

    /// Whether `sender` was asked for the certificate `id` and this is its
    /// first answer. Any other response is one nobody asked for.
    pub fn response(&mut self, id: &CertificateId<T>, sender: &T::SignatureKey) -> bool {
        let asked = self
            .fetches
            .get_mut(&FetchKey::of(id))
            .and_then(|fetch| fetch.asked.get_mut(sender))
            .filter(|asked| asked.id == *id && !asked.answered);
        match asked {
            Some(asked) => {
                asked.answered = true;
                true
            },
            None => false,
        }
    }

    /// Drop the fetches at or below `floor`, the decide floor, where consensus
    /// takes no certificate any more.
    pub fn gc(&mut self, floor: ViewNumber) {
        self.fetches.retain(|key, _| key.view > floor);
    }

    fn is_silenced(&self, peer: &T::SignatureKey, now: Instant) -> bool {
        self.silenced.get(peer).is_some_and(|until| now < *until)
    }

    /// When a grace period ends or the deadline of an asked peer passes.
    fn next_due(&self) -> Option<Instant> {
        self.fetches.values().filter_map(Fetch::next_event).min()
    }

    /// Silence the peers whose deadline has passed, and hear again those
    /// whose silence is over. A fetch that is still here is of a certificate
    /// the node lacks, so whatever such a peer sent, it was not the
    /// certificate.
    fn silence_overdue(&mut self, now: Instant) {
        self.silenced.retain(|_, until| now < *until);
        for fetch in self.fetches.values_mut() {
            let overdue: Vec<_> = fetch
                .asked
                .extract_if(|_, asked| asked.deadline <= now)
                .map(|(peer, _)| peer)
                .collect();
            if overdue.is_empty() {
                continue;
            }
            fetch.width = MAX_ASKED;
            let until = now + SILENCE;
            self.silenced
                .extend(overdue.into_iter().map(|peer| (peer, until)));
        }
        let silenced = &self.silenced;
        for fetch in self.fetches.values_mut() {
            fetch.waiting.retain(|peer, _| !silenced.contains_key(peer));
        }
    }
}

/// What a fetch is of: the certificate of one kind at one view and epoch.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FetchKey {
    kind: CertificateKind,
    view: ViewNumber,
    epoch: EpochNumber,
}

impl FetchKey {
    fn of<T: NodeType>(id: &CertificateId<T>) -> Self {
        Self {
            kind: id.kind,
            view: id.view,
            epoch: id.epoch,
        }
    }
}

/// The fetch of one certificate.
struct Fetch<T: NodeType> {
    /// When the grace period ends.
    ask_at: Instant,
    /// The announcers not asked yet, and the certificate each named.
    waiting: HashMap<T::SignatureKey, CertificateId<T>>,
    /// The announcers asked, until their deadline.
    asked: HashMap<T::SignatureKey, Asked<T>>,
    /// How many peers are asked at a time: one, until one does not deliver.
    width: usize,
}

struct Asked<T: NodeType> {
    id: CertificateId<T>,
    deadline: Instant,
    answered: bool,
}

impl<T: NodeType> Fetch<T> {
    fn starting(ask_at: Instant) -> Self {
        Self {
            ask_at,
            waiting: HashMap::new(),
            asked: HashMap::new(),
            width: 1,
        }
    }

    /// Ask as many waiting announcers as there is room for, once the grace
    /// period is over. They are drawn at random: the order of arrival is one
    /// a peer that announces early, and falsely, would control.
    fn ask(&mut self, now: Instant) -> Vec<(T::SignatureKey, CertificateId<T>)> {
        if now < self.ask_at {
            return Vec::new();
        }
        let room = self.width.saturating_sub(self.asked.len());
        let chosen = self
            .waiting
            .keys()
            .cloned()
            .choose_multiple(&mut rand::thread_rng(), room);
        let mut requests = Vec::new();
        for peer in chosen {
            let Some(id) = self.waiting.remove(&peer) else {
                continue;
            };
            let asked = Asked {
                id,
                deadline: now + FETCH_RETRY,
                answered: false,
            };
            self.asked.insert(peer.clone(), asked);
            requests.push((peer, id));
        }
        requests
    }

    /// When this fetch next needs [`CertificateFetcher::requests`] to run.
    fn next_event(&self) -> Option<Instant> {
        let has_room = !self.waiting.is_empty() && self.asked.len() < self.width;
        let deadlines = self.asked.values().map(|asked| asked.deadline);
        deadlines.chain(has_room.then_some(self.ask_at)).min()
    }

    /// Nobody is asked and nobody is left to ask.
    fn is_idle(&self) -> bool {
        self.waiting.is_empty() && self.asked.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use committable::Commitment;
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::{
        data::{EpochNumber, ViewNumber},
        signature_key::BLSPubKey,
        traits::signature_key::SignatureKey,
    };
    use tokio::time::Instant;

    use super::{CertificateFetcher, FETCH_GRACE, FETCH_RETRY, MAX_ASKED, SILENCE};
    use crate::message::certificate::{CertificateId, CertificateKind};

    type Fetcher = CertificateFetcher<TestTypes>;

    fn key(index: u64) -> BLSPubKey {
        BLSPubKey::generated_from_seed_indexed([0; 32], index).0
    }

    fn id(view: u64, epoch: u64) -> CertificateId<TestTypes> {
        CertificateId {
            kind: CertificateKind::Certificate2,
            view: ViewNumber::new(view),
            epoch: EpochNumber::new(epoch),
            leaf_commit: Commitment::from_raw([view as u8; 32]),
        }
    }

    fn always(_: CertificateKind, _: ViewNumber, _: EpochNumber) -> bool {
        true
    }

    fn never(_: CertificateKind, _: ViewNumber, _: EpochNumber) -> bool {
        false
    }

    /// A fetcher that `announcers` sent a hint for `id` at `start`.
    fn hinted(id: CertificateId<TestTypes>, announcers: u64, start: Instant) -> Fetcher {
        let mut fetcher = Fetcher::default();
        for announcer in 0..announcers {
            fetcher.hint(id, key(announcer), start);
        }
        fetcher
    }

    /// Nothing is asked during the grace period, and one announcer after it,
    /// however many there are.
    #[tokio::test]
    async fn one_announcer_is_asked_after_the_grace_period() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 4, start);

        let early = fetcher.requests(start + FETCH_GRACE / 2, always);
        assert!(early.is_empty(), "asked during the grace period: {early:?}");

        let requests = fetcher.requests(start + FETCH_GRACE, always);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1, id(3, 1));
        assert!(
            fetcher.requests(start + FETCH_GRACE, always).is_empty(),
            "no second announcer is asked while the first has time to deliver"
        );
    }

    /// A certificate that arrives during the grace period is never asked for,
    /// and one that arrives after the request ends the fetch without anybody
    /// being silenced.
    #[tokio::test]
    async fn a_certificate_no_longer_wanted_is_not_asked_for() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 2, start);
        assert!(fetcher.requests(start + FETCH_GRACE, never).is_empty());
        assert!(fetcher.fetches.is_empty());

        let mut fetcher = hinted(id(3, 1), 2, start);
        assert_eq!(fetcher.requests(start + FETCH_GRACE, always).len(), 1);
        let late = start + FETCH_GRACE + FETCH_RETRY;
        assert!(fetcher.requests(late, never).is_empty());
        assert!(fetcher.fetches.is_empty() && fetcher.silenced.is_empty());
    }

    /// A peer that does not deliver by its deadline is silenced, and up to
    /// `MAX_ASKED` of the other announcers are asked at once from then on.
    #[tokio::test]
    async fn a_peer_that_does_not_deliver_is_replaced_by_several() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 6, start);
        let first = fetcher.requests(start + FETCH_GRACE, always);
        let failed = first[0].0;

        let retry = start + FETCH_GRACE + FETCH_RETRY;
        let second = fetcher.requests(retry, always);

        let asked: HashSet<_> = second.iter().map(|(peer, _)| *peer).collect();
        assert_eq!(asked.len(), MAX_ASKED);
        assert!(!asked.contains(&failed), "the failed peer is asked again");
        assert!(fetcher.silenced.contains_key(&failed));
        assert!(
            fetcher.requests(retry, always).is_empty(),
            "more than MAX_ASKED peers are asked at a time"
        );
    }

    /// A silenced peer's hints are ignored for `SILENCE`, for every
    /// certificate whatever its epoch, and count again after it.
    #[tokio::test]
    async fn a_silenced_peer_is_ignored_until_its_silence_ends() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        fetcher.hint(id(4, 1), key(0), start);
        let retry = start + FETCH_GRACE + FETCH_RETRY;
        assert!(fetcher.requests(retry, always).is_empty());
        assert!(fetcher.fetches.is_empty(), "the pending hint is dropped");

        fetcher.hint(id(5, 1), key(0), retry);
        fetcher.hint(id(12, 2), key(0), retry + SILENCE - FETCH_GRACE);
        assert!(fetcher.fetches.is_empty(), "a later hint is ignored");

        let heard = retry + SILENCE;
        fetcher.hint(id(13, 2), key(0), heard);
        let requests = fetcher.requests(heard + FETCH_GRACE, always);
        assert_eq!(requests, [(key(0), id(13, 2))]);
        assert!(fetcher.silenced.is_empty(), "a silence that ended is kept");
    }

    /// The two certificates of a view and epoch are fetched separately, and
    /// each fetch ends when its own certificate is no longer wanted.
    #[tokio::test]
    async fn each_kind_of_certificate_has_its_own_fetch() {
        let start = Instant::now();
        let cert1 = CertificateId {
            kind: CertificateKind::Certificate1,
            ..id(3, 1)
        };
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.hint(cert1, key(0), start);

        let mut requests = fetcher.requests(start + FETCH_GRACE, always);
        requests.sort_by_key(|(_, id)| id.kind == CertificateKind::Certificate2);
        assert_eq!(requests, [(key(0), cert1), (key(0), id(3, 1))]);

        assert!(fetcher.response(&cert1, &key(0)));
        assert!(fetcher.response(&id(3, 1), &key(0)), "the other answer");

        let lacks_cert2 = |kind, _, _| kind == CertificateKind::Certificate2;
        fetcher.requests(start + FETCH_GRACE, lacks_cert2);
        assert_eq!(fetcher.fetches.len(), 1);
        assert!(!fetcher.response(&cert1, &key(0)), "that fetch has ended");
    }

    /// A peer silenced for one kind of certificate is not listened to for
    /// the other either.
    #[tokio::test]
    async fn a_silenced_peer_is_ignored_for_every_kind() {
        let start = Instant::now();
        let cert1 = CertificateId {
            kind: CertificateKind::Certificate1,
            ..id(4, 1)
        };
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        let retry = start + FETCH_GRACE + FETCH_RETRY;
        fetcher.requests(retry, always);

        fetcher.hint(cert1, key(0), retry);

        assert!(fetcher.fetches.is_empty());
    }

    /// Only the first hint of a peer for a kind of certificate at a view and
    /// epoch counts: it cannot name a second one there, nor be asked twice.
    #[tokio::test]
    async fn a_peer_gets_one_hint_for_a_view_and_epoch() {
        let start = Instant::now();
        let other_leaf = CertificateId {
            leaf_commit: Commitment::from_raw([9; 32]),
            ..id(3, 1)
        };
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.hint(other_leaf, key(0), start);
        assert_eq!(
            fetcher.requests(start + FETCH_GRACE, always),
            [(key(0), id(3, 1))]
        );

        fetcher.hint(other_leaf, key(0), start + FETCH_GRACE);
        assert!(fetcher.requests(start + FETCH_GRACE, always).is_empty());
    }

    /// A response is accepted from a peer that was asked, for the certificate
    /// it was asked for, once and within its deadline.
    #[tokio::test]
    async fn only_the_response_to_a_request_is_accepted() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 1, start);
        assert!(
            !fetcher.response(&id(3, 1), &key(0)),
            "the peer was not asked yet"
        );
        fetcher.requests(start + FETCH_GRACE, always);

        assert!(!fetcher.response(&id(3, 1), &key(1)), "another peer");
        assert!(!fetcher.response(&id(4, 1), &key(0)), "another view");
        assert!(fetcher.response(&id(3, 1), &key(0)));
        assert!(!fetcher.response(&id(3, 1), &key(0)), "a second answer");

        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        fetcher.requests(start + FETCH_GRACE + FETCH_RETRY, always);
        assert!(!fetcher.response(&id(3, 1), &key(0)), "a late answer");
    }

    /// Garbage collection drops the fetches up to the decide floor. A silence
    /// outlasts the fetch it began in.
    #[tokio::test]
    async fn gc_drops_fetches_up_to_the_floor() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        fetcher.hint(id(4, 1), key(1), start);
        fetcher.requests(start + FETCH_GRACE + FETCH_RETRY, always);
        assert!(fetcher.silenced.contains_key(&key(0)));

        fetcher.gc(ViewNumber::new(3));
        assert_eq!(fetcher.fetches.len(), 1, "the fetch above the floor stays");

        fetcher.gc(ViewNumber::new(4));
        assert!(fetcher.fetches.is_empty());
        assert_eq!(fetcher.silenced.len(), 1);
    }

    /// A request is due at the end of the grace period, then at the deadline
    /// of the peer asked, and never while there is nothing to fetch.
    #[tokio::test]
    async fn requests_are_due_at_the_grace_period_and_the_deadline() {
        let mut fetcher = Fetcher::default();
        assert_eq!(fetcher.next_due(), None);

        let start = Instant::now();
        fetcher.hint(id(3, 1), key(0), start);
        let asking = start + FETCH_GRACE;
        assert_eq!(fetcher.next_due(), Some(asking));

        fetcher.requests(asking, always);
        fetcher.hint(id(3, 1), key(1), asking);
        let deadline = asking + FETCH_RETRY;
        assert_eq!(
            fetcher.next_due(),
            Some(deadline),
            "a second announcer waits for the deadline of the first"
        );

        fetcher.requests(deadline, always);
        assert_eq!(fetcher.next_due(), Some(deadline + FETCH_RETRY));
        fetcher.requests(deadline + FETCH_RETRY, always);
        assert_eq!(fetcher.next_due(), None);
    }
}
