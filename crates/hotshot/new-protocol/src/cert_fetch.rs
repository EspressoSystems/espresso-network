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
/// asks others as well. It covers the way there and back and the
/// verification of the certificate. A peer that sent nothing by then is no
/// longer listened to; one whose answer is still being verified is. An
/// answer that comes later is still taken.
///
/// A starting value, to be tuned from benchmarks.
pub const FETCH_RETRY: Duration = Duration::from_secs(2);

/// The most peers a node asks for one certificate at a time.
pub const MAX_ASKED: usize = 3;

/// How long a node ignores the hints of a peer that did not deliver.
///
/// The silence starts only when one of the peer's deadlines passes. Until
/// then the peer is asked once for each certificate it announced, and a peer
/// that announces falsely can announce each kind at every view and epoch the
/// node admits. It can do so again once its silence ends. The silence is
/// short enough that a peer whose answer was lost is heard again: there may
/// be few peers that hold a certificate.
pub const SILENCE: Duration = Duration::from_secs(60);

/// The requesting half of certificate fetching.
///
/// A peer that obtains a certificate it does not relay broadcasts a hint. A
/// node that does not hold the certificate notes who announced it and, if the
/// certificate has not come by other means when the grace period ends, asks
/// one of the announcers for it.
///
/// A hint is a claim nobody checked, so each costs at most a request: one
/// announcer is asked first, [`MAX_ASKED`] at a time once one did not
/// deliver, and a peer that sent nothing by its deadline, or whose answer the
/// verifier rejected, is not listened to for [`SILENCE`], whichever kind of
/// certificate it announces. That does not bound how many requests a peer
/// that announces falsely draws before one of its deadlines passes: see
/// [`SILENCE`].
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
            fetch.wake(now);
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
    /// at a view and epoch, and whether it has a copy of it to verify. A fetch
    /// of one it no longer lacks ends here, which is how a certificate that
    /// arrives in time costs no request.
    pub fn requests(
        &mut self,
        now: Instant,
        wanted: impl Fn(CertificateKind, ViewNumber, EpochNumber) -> Wanted,
    ) -> Vec<(T::SignatureKey, CertificateId<T>)> {
        self.settle(now, wanted);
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
    ///
    /// The first answer is taken however late it comes, as long as the fetch
    /// lasts: a holder announces a certificate once and serves a requester
    /// once, so a copy turned away would not come again.
    pub fn response(&mut self, id: &CertificateId<T>, sender: &T::SignatureKey) -> bool {
        self.fetches
            .get_mut(&FetchKey::of(id))
            .and_then(|fetch| fetch.asked.get_mut(sender))
            .filter(|asked| asked.id == *id)
            .is_some_and(|asked| asked.answer.take())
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

    /// End the fetches of the certificates the node no longer wants, silence
    /// the peers that did not deliver, and hear again those whose silence is
    /// over.
    ///
    /// A peer did not deliver if its deadline passed with no answer, or if
    /// the node still lacks the certificate and has no copy of it left to
    /// verify once the peer's answer was taken: the verifier rejected it. A
    /// peer whose answer the verifier still holds, maybe until the stake table
    /// of its epoch is loaded, is not silenced. A silenced peer stays on
    /// record, and an answer it sends later is still taken; it does not end
    /// the silence.
    fn settle(
        &mut self,
        now: Instant,
        wanted: impl Fn(CertificateKind, ViewNumber, EpochNumber) -> Wanted,
    ) {
        self.silenced.retain(|_, until| now < *until);
        let until = now + SILENCE;
        let silenced = &mut self.silenced;
        self.fetches.retain(|key, fetch| {
            let wanted = wanted(key.kind, key.view, key.epoch);
            if wanted != Wanted::No {
                let failed = fetch.settle(now, wanted);
                silenced.extend(failed.into_iter().map(|peer| (peer, until)));
            }
            wanted != Wanted::No
        });
        let silenced = &self.silenced;
        for fetch in self.fetches.values_mut() {
            fetch.waiting.retain(|peer, _| !silenced.contains_key(peer));
        }
    }
}

/// Whether the node still wants a certificate it is fetching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// It holds the certificate, or would no longer act on it.
    No,
    /// It lacks the certificate and has no copy of it to verify.
    Yes,
    /// It lacks the certificate but has a copy of it to verify: one being
    /// verified, or one waiting for the stake table of its epoch.
    Verifying,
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
///
/// A fetch lasts until [`CertificateFetcher::requests`] finds that the node
/// holds the certificate or no longer wants it, or [`CertificateFetcher::gc`]
/// drops it. Every peer it asked stays on record until then, so that the
/// peer's first answer is taken whenever it comes; there is one entry per
/// announcer, asked or not.
struct Fetch<T: NodeType> {
    /// When the grace period ends.
    ask_at: Instant,
    /// The announcers not asked yet, and the certificate each named.
    waiting: HashMap<T::SignatureKey, CertificateId<T>>,
    /// The announcers asked.
    asked: HashMap<T::SignatureKey, Asked<T>>,
    /// How many asked peers are waited for at a time: one, until one does
    /// not deliver.
    width: usize,
}

struct Asked<T: NodeType> {
    id: CertificateId<T>,
    answer: Answer,
}

/// Where the answer of an asked peer stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// None came yet, and the peer is waited for until then.
    Due(Instant),
    /// None came by the deadline. One that comes now is still taken.
    Overdue,
    /// One came and was taken, and nothing more is taken from the peer. If it
    /// came before the deadline, the peer is still waited for until then, so
    /// that nobody else is asked while its answer is verified.
    Taken(Option<Instant>),
    /// One came and was taken, and the verifier rejected it.
    Rejected,
}

impl Answer {
    /// Until when the peer is waited for, if that is still ahead.
    fn deadline(self) -> Option<Instant> {
        match self {
            Self::Due(deadline) | Self::Taken(Some(deadline)) => Some(deadline),
            Self::Overdue | Self::Taken(None) | Self::Rejected => None,
        }
    }

    /// The answer at `now`, given what the node has of the certificate.
    fn settle(self, now: Instant, wanted: Wanted) -> Self {
        match self {
            Self::Taken(_) if wanted == Wanted::Yes => Self::Rejected,
            Self::Due(deadline) if deadline <= now => Self::Overdue,
            Self::Taken(Some(deadline)) if deadline <= now => Self::Taken(None),
            answer => answer,
        }
    }

    /// The peer did not deliver.
    fn failed(self) -> bool {
        matches!(self, Self::Overdue | Self::Rejected)
    }

    /// Take an answer that came now, if it is the peer's first.
    fn take(&mut self) -> bool {
        *self = match *self {
            Self::Due(deadline) => Self::Taken(Some(deadline)),
            Self::Overdue => Self::Taken(None),
            Self::Taken(_) | Self::Rejected => return false,
        };
        true
    }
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

    /// Start over, with a grace period of its own and one peer at a time, if
    /// nobody is waited for and nobody is left to ask. Such a fetch is kept
    /// only for the answers of the peers it asked, and a new announcer, which
    /// may name another leaf, must not skip the grace period in which the
    /// node's own tally usually completes.
    fn wake(&mut self, now: Instant) {
        if self.waiting.is_empty() && self.waited_for() == 0 {
            self.ask_at = now + FETCH_GRACE;
            self.width = 1;
        }
    }

    /// Ask as many waiting announcers as there is room for, once the grace
    /// period is over. They are drawn at random: the order of arrival is one
    /// a peer that announces early, and falsely, would control.
    fn ask(&mut self, now: Instant) -> Vec<(T::SignatureKey, CertificateId<T>)> {
        if now < self.ask_at {
            return Vec::new();
        }
        let room = self.width.saturating_sub(self.waited_for());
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
                answer: Answer::Due(now + FETCH_RETRY),
            };
            self.asked.insert(peer.clone(), asked);
            requests.push((peer, id));
        }
        requests
    }

    /// Settle the answers of the asked peers at `now`, and return the peers
    /// that have just failed to deliver. From then on [`MAX_ASKED`] peers are
    /// waited for at a time. A peer whose answer is still being verified at
    /// its deadline only stops being waited for, so one more is asked.
    fn settle(&mut self, now: Instant, wanted: Wanted) -> Vec<T::SignatureKey> {
        let mut failed = Vec::new();
        for (peer, asked) in &mut self.asked {
            let settled = asked.answer.settle(now, wanted);
            if settled.failed() && !asked.answer.failed() {
                failed.push(peer.clone());
            }
            asked.answer = settled;
        }
        if !failed.is_empty() {
            self.width = MAX_ASKED;
        }
        failed
    }

    /// How many asked peers are waited for: those whose deadline is ahead.
    fn waited_for(&self) -> usize {
        self.deadlines().count()
    }

    fn deadlines(&self) -> impl Iterator<Item = Instant> + '_ {
        self.asked
            .values()
            .filter_map(|asked| asked.answer.deadline())
    }

    /// When this fetch next needs [`CertificateFetcher::requests`] to run. A
    /// peer whose deadline passed has none: it stays on record only for its
    /// answer.
    fn next_event(&self) -> Option<Instant> {
        let has_room = !self.waiting.is_empty() && self.waited_for() < self.width;
        self.deadlines()
            .chain(has_room.then_some(self.ask_at))
            .min()
    }

    /// Nobody was asked and nobody is left to ask: every announcer was
    /// silenced before its turn came.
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

    use super::{
        CertificateFetcher, FETCH_GRACE, FETCH_RETRY, FetchKey, MAX_ASKED, SILENCE, Wanted,
    };
    use crate::message::certificate::{CertificateId, CertificateKind};

    type Fetcher = CertificateFetcher<TestTypes>;

    fn fetching(fetcher: &Fetcher, id: CertificateId<TestTypes>) -> bool {
        fetcher.fetches.contains_key(&FetchKey::of(&id))
    }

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

    /// The node lacks every certificate, and has no copy of any to verify.
    fn always(_: CertificateKind, _: ViewNumber, _: EpochNumber) -> Wanted {
        Wanted::Yes
    }

    fn never(_: CertificateKind, _: ViewNumber, _: EpochNumber) -> Wanted {
        Wanted::No
    }

    /// The node lacks every certificate, and has a copy of each to verify.
    fn verifying(_: CertificateKind, _: ViewNumber, _: EpochNumber) -> Wanted {
        Wanted::Verifying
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

    /// A peer whose answer is still being verified is waited for until its
    /// deadline, and not silenced then: the fetch asks one more announcer,
    /// not `MAX_ASKED`. Should the verifier reject the answer later, the peer
    /// is silenced then.
    #[tokio::test]
    async fn a_peer_whose_answer_is_being_verified_is_not_silenced() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 6, start);
        let first = fetcher.requests(start + FETCH_GRACE, always);
        let answered = first[0].0;
        assert!(fetcher.response(&id(3, 1), &answered));

        let verifying_still = start + FETCH_GRACE + FETCH_RETRY / 2;
        let early = fetcher.requests(verifying_still, verifying);
        assert!(early.is_empty(), "asked before the deadline: {early:?}");

        let deadline = start + FETCH_GRACE + FETCH_RETRY;
        let next = fetcher.requests(deadline, verifying);
        assert!(!fetcher.silenced.contains_key(&answered));
        assert_eq!(next.len(), 1, "{next:?}");
        assert_ne!(next[0].0, answered);

        fetcher.requests(deadline, always);
        assert!(fetcher.silenced.contains_key(&answered), "once rejected");
    }

    /// A peer whose answer the verifier rejected is silenced when that is
    /// seen, before its deadline, and the fetch turns to `MAX_ASKED` others.
    #[tokio::test]
    async fn a_peer_whose_answer_is_rejected_is_silenced() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 6, start);
        let first = fetcher.requests(start + FETCH_GRACE, always);
        let answered = first[0].0;
        assert!(fetcher.response(&id(3, 1), &answered));

        let next = fetcher.requests(start + FETCH_GRACE + FETCH_RETRY / 2, always);
        assert!(fetcher.silenced.contains_key(&answered));
        assert_eq!(next.len(), MAX_ASKED, "{next:?}");
        assert!(!fetcher.response(&id(3, 1), &answered), "a second answer");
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
        assert!(!fetching(&fetcher, id(4, 1)), "the pending hint is dropped");

        fetcher.hint(id(5, 1), key(0), retry);
        fetcher.hint(id(12, 2), key(0), retry + SILENCE - FETCH_GRACE);
        assert!(
            !fetching(&fetcher, id(5, 1)) && !fetching(&fetcher, id(12, 2)),
            "a later hint is ignored"
        );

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

        let lacks_cert2 = |kind, _, _| match kind {
            CertificateKind::Certificate2 => Wanted::Verifying,
            CertificateKind::Certificate1 => Wanted::No,
        };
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

        assert!(!fetching(&fetcher, cert1));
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
    /// it was asked for, once.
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
    }

    /// An answer that comes after the peer's deadline is still taken, once,
    /// and for the certificate asked for only. The peer stays silenced.
    #[tokio::test]
    async fn a_late_answer_is_accepted_once() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        let late = start + FETCH_GRACE + 2 * FETCH_RETRY;
        fetcher.requests(late, always);
        assert!(fetcher.silenced.contains_key(&key(0)));

        let other_leaf = CertificateId {
            leaf_commit: Commitment::from_raw([9; 32]),
            ..id(3, 1)
        };
        assert!(!fetcher.response(&other_leaf, &key(0)), "another leaf");
        assert!(fetcher.response(&id(3, 1), &key(0)), "the late answer");
        assert!(!fetcher.response(&id(3, 1), &key(0)), "a second answer");
        fetcher.requests(late, verifying);
        assert!(fetcher.silenced.contains_key(&key(0)));
    }

    /// A peer whose deadline passed stays on record for its answer, but
    /// schedules nothing: a fetch with only such peers is due never, not at a
    /// time already past.
    #[tokio::test]
    async fn a_peer_past_its_deadline_is_kept_but_not_waited_for() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        fetcher.requests(start + FETCH_GRACE + FETCH_RETRY, always);

        assert!(fetching(&fetcher, id(3, 1)), "the fetch has ended");
        assert_eq!(fetcher.next_due(), None);
        assert!(fetcher.response(&id(3, 1), &key(0)));
    }

    /// A fetch that nobody is waited for or left to ask in starts over when a
    /// new announcer comes: after a grace period, one peer at a time. The
    /// peers it asked before stay on record.
    #[tokio::test]
    async fn a_new_announcer_restarts_a_quiet_fetch() {
        let start = Instant::now();
        let mut fetcher = hinted(id(3, 1), 1, start);
        fetcher.requests(start + FETCH_GRACE, always);
        let quiet = start + FETCH_GRACE + FETCH_RETRY;
        fetcher.requests(quiet, always);

        let later = quiet + FETCH_RETRY;
        for announcer in 1..=MAX_ASKED as u64 {
            fetcher.hint(id(3, 1), key(announcer), later);
        }
        assert_eq!(fetcher.next_due(), Some(later + FETCH_GRACE));
        let early = fetcher.requests(later, always);
        assert!(early.is_empty(), "asked during the grace period: {early:?}");
        assert_eq!(fetcher.requests(later + FETCH_GRACE, always).len(), 1);
        assert!(
            fetcher.response(&id(3, 1), &key(0)),
            "the first peer's answer"
        );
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
