//! The payloads a consensus node hands its stores before their blocks are decided.
//!
//! The writer [offers](PayloadQueue::offer) each payload once. The connections of the
//! [payload stream](server) take them in turn, and a store acknowledges each payload once it is
//! durable, which the writer learns from the [acknowledgements](Acks). A payload sent to a
//! subscription that ends before it is acknowledged is offered again.
//!
//! The queue holds every payload from its offer until its acknowledgement, and is
//! [full](PayloadQueue::is_full) once it holds its capacity. Consensus then takes no input that
//! leads to more offers, until acknowledgements make room.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use bytes::Bytes;
use hotshot_types::data::{VidCommitment2, ViewNumber};
use tokio::sync::{Notify, mpsc};

pub mod server;

/// How many payloads a queue holds unacknowledged before it is full, unless configured
/// otherwise. At the target payload size of 100 MiB, the queue holds at most about 5 GiB.
pub const DEFAULT_CAPACITY: NonZeroUsize = NonZeroUsize::new(50).expect("50 > 0");

/// How many payloads a subscription may have unacknowledged. One store that stops acknowledging
/// then holds no more than this, and the others take the rest.
const TAKEN_PER_SUBSCRIPTION: usize = 1;

/// A payload for the stores.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    /// The view the block was proposed in.
    pub view: ViewNumber,

    /// The block's payload commitment.
    pub commitment: VidCommitment2,

    /// The block's namespace table, as the header encodes it.
    pub ns_table: Bytes,

    pub payload: Bytes,
}

/// A payload a store reported durable: its view and commitment.
pub type Acked = (ViewNumber, VidCommitment2);

/// The payloads the writer offers, shared between the writer and the payload stream.
#[derive(Clone, Debug)]
pub struct PayloadQueue {
    shared: Arc<Shared>,

    /// Each payload acknowledged while the queue held it, once. These are no more than the
    /// payloads offered, and consensus offers few while the queue is full.
    acks: mpsc::UnboundedSender<Acked>,
}

/// The acknowledgements of the payloads offered.
pub type Acks = mpsc::UnboundedReceiver<Acked>;

impl PayloadQueue {
    /// A queue of [`DEFAULT_CAPACITY`], and the acknowledgements of what is offered on it.
    pub fn new() -> (Self, Acks) {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// A queue that is full once it holds `capacity` payloads unacknowledged, and the
    /// acknowledgements of what is offered on it.
    pub fn with_capacity(capacity: NonZeroUsize) -> (Self, Acks) {
        let (acks, acks_rx) = mpsc::unbounded_channel();
        let shared = Shared {
            capacity: capacity.get(),
            state: Mutex::default(),
            offered: Notify::new(),
        };
        let queue = Self {
            shared: Arc::new(shared),
            acks,
        };
        (queue, acks_rx)
    }

    /// Offers `offer` to the next subscription that asks, unless the queue holds it already. A
    /// full queue takes it too: the capacity bounds what consensus takes in, which an offer
    /// already follows from.
    pub fn offer(&self, offer: Offer) {
        let key = (offer.view, offer.commitment);
        {
            let mut state = self.shared.lock();
            if state.held.contains_key(&key) {
                return;
            }
            state.offers += 1;
            let number = state.offers;
            state.held.insert(key, (number, Arc::new(offer)));
            state.untaken.insert(key);
        }
        self.shared.offered.notify_waiters();
    }

    /// Reports the payload `acked` durable, as a store does, which frees it.
    pub fn ack(&self, acked: Acked) {
        {
            let mut state = self.shared.lock();
            if state.held.remove(&acked).is_none() {
                return;
            }
            state.untaken.remove(&acked);
        }
        // The subscription that had it may take another one now.
        self.shared.offered.notify_waiters();
        let _ = self.acks.send(acked);
    }

    /// Whether the queue holds its capacity.
    pub fn is_full(&self) -> bool {
        self.shared.lock().held.len() >= self.shared.capacity
    }

    /// A subscription, which takes its share of the offers.
    pub fn subscribe(&self) -> Subscription {
        Subscription {
            shared: self.shared.clone(),
            taken: BTreeSet::new(),
        }
    }
}

#[derive(Debug)]
struct Shared {
    capacity: usize,
    state: Mutex<State>,

    /// Wakes the subscriptions when there is an offer to take, or one of them may take another.
    offered: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding the lock.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Default)]
struct State {
    /// The payloads offered and not yet acknowledged, each with the number of its offer.
    held: BTreeMap<Acked, (u64, Arc<Offer>)>,

    /// How many offers the queue took. A payload offered again after its acknowledgement gets
    /// a new number, so that the subscription that had it before does not count it as its own.
    offers: u64,

    /// Those of them that no subscription has, in view order.
    untaken: BTreeSet<Acked>,
}

impl State {
    /// Whether the queue still holds the offer `taken` names, with its number.
    fn holds(&self, (key, number): &(Acked, u64)) -> bool {
        self.held.get(key).is_some_and(|(held, _)| held == number)
    }
}

/// One subscription's share of the queue.
#[derive(Debug)]
pub struct Subscription {
    shared: Arc<Shared>,

    /// What this subscription took, with the numbers of the offers. An acknowledged one is
    /// forgotten at the next take, and the others are offered again when the subscription ends.
    taken: BTreeSet<(Acked, u64)>,
}

impl Subscription {
    /// The next offer for this subscription, which it then has until it is acknowledged, once
    /// it has fewer than [`TAKEN_PER_SUBSCRIPTION`] unacknowledged. Cancel-safe: an offer is
    /// taken only when it is returned.
    pub async fn next(&mut self) -> Arc<Offer> {
        let shared = self.shared.clone();
        loop {
            let offered = shared.offered.notified();
            tokio::pin!(offered);
            // Registered before looking, so that an offer made after the look wakes it.
            offered.as_mut().enable();
            if let Some(offer) = self.take() {
                return offer;
            }
            offered.await;
        }
    }

    fn take(&mut self) -> Option<Arc<Offer>> {
        let mut state = self.shared.lock();
        self.taken.retain(|taken| state.holds(taken));
        if self.taken.len() >= TAKEN_PER_SUBSCRIPTION {
            return None;
        }
        let key = state.untaken.pop_first()?;
        let (number, offer) = state.held[&key].clone();
        self.taken.insert((key, number));
        Some(offer)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        let mut again = false;
        for taken in std::mem::take(&mut self.taken) {
            if state.holds(&taken) {
                state.untaken.insert(taken.0);
                again = true;
            }
        }
        drop(state);
        if again {
            self.shared.offered.notify_waiters();
        }
    }
}

/// A distinct payload commitment per `n`.
#[cfg(test)]
pub(crate) fn commitment(n: u8) -> VidCommitment2 {
    VidCommitment2 {
        commit: vid::utils::blake3::Blake3Node::new([n; 32]),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    fn offer(view: u64) -> Offer {
        Offer {
            view: ViewNumber::new(view),
            commitment: commitment(view as u8),
            ns_table: Bytes::new(),
            payload: Bytes::from(vec![view as u8]),
        }
    }

    fn key(view: u64) -> Acked {
        (ViewNumber::new(view), commitment(view as u8))
    }

    async fn next(subscription: &mut Subscription) -> u64 {
        *timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("an offer")
            .view
    }

    /// The queue is full while it holds its capacity unacknowledged, taken or not, and an
    /// acknowledgement makes room.
    #[tokio::test]
    async fn is_full_until_an_acknowledgement() {
        let (queue, mut acks) = PayloadQueue::with_capacity(NonZeroUsize::new(2).unwrap());
        let mut subscription = queue.subscribe();
        queue.offer(offer(1));
        assert!(!queue.is_full());
        queue.offer(offer(2));
        assert!(queue.is_full());

        assert_eq!(next(&mut subscription).await, 1);
        assert!(queue.is_full(), "a taken payload is still held");

        queue.ack(key(1));
        assert!(!queue.is_full());
        assert_eq!(acks.recv().await, Some(key(1)));
    }

    /// An acknowledgement reaches the writer once, and one of a payload not held not at all.
    #[tokio::test]
    async fn acknowledges_each_held_payload_once() {
        let (queue, mut acks) = PayloadQueue::new();
        queue.offer(offer(1));
        queue.ack(key(1));
        queue.ack(key(1));
        queue.ack(key(9));
        assert_eq!(acks.try_recv(), Ok(key(1)));
        assert!(acks.try_recv().is_err());
    }

    /// A payload offered again while the queue holds it is not sent again.
    #[tokio::test]
    async fn an_offer_held_already_is_not_sent_again() {
        let (queue, _acks) = PayloadQueue::new();
        let mut first = queue.subscribe();
        let mut second = queue.subscribe();
        queue.offer(offer(1));
        assert_eq!(next(&mut first).await, 1);
        queue.offer(offer(1));
        assert!(
            timeout(Duration::from_millis(50), second.next())
                .await
                .is_err(),
            "the offer is held by the first subscription"
        );
    }

    /// Each offer goes to one subscription, in view order, and one not acknowledged when its
    /// subscription ends goes to another.
    #[tokio::test]
    async fn an_unacknowledged_offer_goes_to_another_subscription() {
        let (queue, _acks) = PayloadQueue::new();
        let mut first = queue.subscribe();
        let mut second = queue.subscribe();
        queue.offer(offer(2));
        queue.offer(offer(1));
        assert_eq!(next(&mut first).await, 1);
        assert_eq!(next(&mut second).await, 2);

        queue.ack(key(1));
        drop(first);
        assert!(
            timeout(Duration::from_millis(50), second.next())
                .await
                .is_err(),
            "an acknowledged offer is not offered again"
        );
        drop(second);
        let mut third = queue.subscribe();
        assert_eq!(next(&mut third).await, 2);
    }

    /// A subscription takes no other offer while it has one unacknowledged, and another
    /// subscription takes it instead; the acknowledgement lets it take again.
    #[tokio::test]
    async fn a_subscription_takes_one_at_a_time() {
        let (queue, _acks) = PayloadQueue::new();
        let mut first = queue.subscribe();
        queue.offer(offer(1));
        queue.offer(offer(2));
        queue.offer(offer(3));
        assert_eq!(next(&mut first).await, 1);
        assert!(
            timeout(Duration::from_millis(50), first.next())
                .await
                .is_err(),
            "offer 1 is not acknowledged"
        );
        let mut second = queue.subscribe();
        assert_eq!(next(&mut second).await, 2);
        queue.ack(key(1));
        assert_eq!(next(&mut first).await, 3);
    }

    /// A payload offered again after its acknowledgement is taken again, also by the
    /// subscription that had it before.
    #[tokio::test]
    async fn a_payload_offered_again_after_its_acknowledgement_is_sent() {
        let (queue, _acks) = PayloadQueue::new();
        let mut subscription = queue.subscribe();
        queue.offer(offer(1));
        assert_eq!(next(&mut subscription).await, 1);
        queue.ack(key(1));
        queue.offer(offer(1));
        assert_eq!(next(&mut subscription).await, 1);
    }

    /// A subscription waiting for an offer is woken by it.
    #[tokio::test]
    async fn a_waiting_subscription_gets_a_later_offer() {
        let (queue, _acks) = PayloadQueue::new();
        let mut subscription = queue.subscribe();
        let waiting = tokio::spawn(async move { next(&mut subscription).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        queue.offer(offer(3));
        assert_eq!(waiting.await.unwrap(), 3);
    }
}
