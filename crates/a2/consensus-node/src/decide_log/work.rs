//! The heights of the decide log the dispatcher finds, for the subscriptions to take in turn.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;

/// The heights found and not taken yet, each queued once, at most `capacity` of them unless
/// subscriptions give heights back.
#[derive(Clone, Debug)]
pub(crate) struct WorkQueue(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    capacity: usize,
    heights: Mutex<BTreeSet<u64>>,

    /// Wakes the subscriptions when there is a height to take.
    queued: Notify,

    /// Wakes the dispatcher when there is room.
    taken: Notify,
}

impl WorkQueue {
    pub(crate) fn new(capacity: usize) -> Self {
        Self(Arc::new(Inner {
            capacity,
            heights: Mutex::default(),
            queued: Notify::new(),
            taken: Notify::new(),
        }))
    }

    /// Queues `height`, once there is room.
    pub(crate) async fn push(&self, height: u64) {
        loop {
            let taken = self.0.taken.notified();
            tokio::pin!(taken);
            // Registered before looking, so that a take after the look wakes it.
            taken.as_mut().enable();
            {
                let mut heights = self.lock();
                if heights.len() < self.0.capacity {
                    heights.insert(height);
                    break;
                }
            }
            taken.await;
        }
        self.0.queued.notify_waiters();
    }

    /// Queues `heights` a subscription took and gives back, whether or not there is room: they
    /// were queued before.
    pub(crate) fn give_back(&self, heights: impl IntoIterator<Item = u64>) {
        let added = {
            let mut queued = self.lock();
            let before = queued.len();
            queued.extend(heights);
            queued.len() > before
        };
        if added {
            self.0.queued.notify_waiters();
        }
    }

    /// The lowest height queued, once there is one. Cancel-safe: a height is taken only when it
    /// is returned.
    pub(crate) async fn take(&self) -> u64 {
        loop {
            let queued = self.0.queued.notified();
            tokio::pin!(queued);
            queued.as_mut().enable();
            let taken = self.lock().pop_first();
            if let Some(height) = taken {
                self.0.taken.notify_waiters();
                return height;
            }
            queued.await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeSet<u64>> {
        // Nothing panics while holding the lock.
        self.0
            .heights
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    /// The dispatcher waits while the queue holds its capacity, and goes on once a height is
    /// taken.
    #[tokio::test]
    async fn push_waits_for_room() {
        let queue = WorkQueue::new(2);
        queue.push(1).await;
        queue.push(2).await;
        let pushing = tokio::spawn({
            let queue = queue.clone();
            async move { queue.push(3).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!pushing.is_finished(), "the queue is full");

        assert_eq!(queue.take().await, 1);
        timeout(Duration::from_secs(5), pushing)
            .await
            .expect("room")
            .unwrap();
        assert_eq!(queue.take().await, 2);
        assert_eq!(queue.take().await, 3);
    }

    /// Heights given back are queued again even when the queue is full, and a waiting take gets
    /// them.
    #[tokio::test]
    async fn given_back_heights_are_taken_again() {
        let queue = WorkQueue::new(1);
        let taking = tokio::spawn({
            let queue = queue.clone();
            async move { queue.take().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        queue.give_back([7, 5]);
        assert_eq!(
            timeout(Duration::from_secs(5), taking)
                .await
                .expect("a height")
                .unwrap(),
            5
        );
        assert_eq!(queue.take().await, 7);
    }
}
