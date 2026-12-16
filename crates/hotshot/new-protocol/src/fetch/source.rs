use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use hotshot_types::{
    data::{VidCommitment2, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    traits::{block_contents::BlockHeader, node_implementation::NodeType},
};
use tokio::task::{AbortHandle, JoinSet};
use tracing::{debug, error, warn};

use super::Check;
use crate::{consensus::Consensus, vid::ObtainedPayload};

/// How long to wait before asking the source again for a payload it did not have, the first time.
///
/// A fresh payload reaches the stores shortly after the nodes that have it vote, so the first
/// retries come soon. The delay doubles with each miss up to [`MAX_RETRY_DELAY`], so a payload
/// that never reaches a store costs few requests.
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// The longest wait between two questions for one payload.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Where a node finds the payloads it is missing, besides its peers: stores that keep payloads,
/// such as its own deployment's.
#[async_trait]
pub trait PayloadSource: Send + Sync {
    /// The payload with VID commitment `commitment`, as consensus encodes payloads, if a store has
    /// it. It is checked against the commitment, so a source need not be trusted.
    async fn payload(&self, commitment: VidCommitment2) -> anyhow::Result<Option<Bytes>>;
}

/// Payload recovery from a [`PayloadSource`]: a payload missing from memory is asked of the
/// source until it has it.
///
/// Asking stops once the payload is obtained, this way or any other, when the node's view times
/// out, or when a decide passes the payload's view. A timeout makes consensus ask again for the
/// payloads it still needs.
pub struct SourceFetcher<T: NodeType> {
    /// Where payloads are asked for, if anywhere.
    source: Option<Arc<dyn PayloadSource>>,

    /// The payloads being asked for, with the tasks that ask.
    asking: HashMap<(ViewNumber, VidCommitment2), AbortHandle>,

    /// The tasks that ask, each ending with its payload, checked against its commitment.
    tasks: JoinSet<ObtainedPayload<T>>,
}

impl<T: NodeType> SourceFetcher<T> {
    pub fn new(source: Option<Arc<dyn PayloadSource>>) -> Self {
        Self {
            source,
            asking: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    /// The next payload the source had.
    pub async fn next(&mut self) -> Option<ObtainedPayload<T>> {
        loop {
            match self.tasks.join_next().await? {
                Ok(payload) => return Some(payload),
                Err(err) if err.is_panic() => error!(%err, "asking for a payload panicked"),
                Err(_) => {},
            }
        }
    }

    /// Asks the source for the payload with commitment `commitment` of the block proposed in
    /// `view` until it has it, unless it is being asked already.
    pub fn request(
        &mut self,
        view: ViewNumber,
        commitment: VidCommitment2,
        consensus: &Consensus<T>,
        membership: &EpochMembershipCoordinator<T>,
    ) {
        let Some(source) = self.source.clone() else {
            return;
        };
        if self.asking.contains_key(&(view, commitment)) {
            return;
        }
        let Some(proposal) = consensus.proposal_with_payload(view, commitment) else {
            warn!(%view, "cannot check a payload from the source without its proposal");
            return;
        };
        let Some(check) = Check::new(
            view,
            proposal.epoch,
            commitment,
            proposal.block_header.metadata().clone(),
            membership,
        ) else {
            warn!(%view, "cannot check a payload from the source without its stake table");
            return;
        };
        let task = self.tasks.spawn(async move {
            let mut delay = RETRY_DELAY;
            loop {
                match source.payload(commitment).await {
                    Ok(Some(data)) => {
                        let check = check.clone();
                        let verified = tokio::task::spawn_blocking(move || check.verify(&data));
                        match verified.await {
                            Ok(Some(payload)) => return payload,
                            Ok(None) => warn!(%view, "a payload from the source does not match"),
                            Err(err) => error!(%view, %err, "checking a payload failed"),
                        }
                    },
                    Ok(None) => debug!(%view, "no store has the payload yet"),
                    Err(err) => debug!(%view, err = format!("{err:#}"), "asking the source failed"),
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RETRY_DELAY);
            }
        });
        self.asking.insert((view, commitment), task);
    }

    /// Stops asking for a payload this node now has.
    pub fn obtained(&mut self, view: ViewNumber, commitment: VidCommitment2) {
        if let Some(task) = self.asking.remove(&(view, commitment)) {
            task.abort();
        }
    }

    /// Stops asking for every payload, once the node's view timed out.
    pub fn view_timed_out(&mut self) {
        for (_, task) in self.asking.drain() {
            task.abort();
        }
    }

    /// Stops asking for the payloads of views before `view`, that of a block just decided.
    ///
    /// The decided block's own payload is still asked for: it is needed to vote on the block's
    /// children, and a decide can follow the request at once.
    pub fn gc(&mut self, view: ViewNumber) {
        self.asking.retain(|(v, _), task| {
            let keep = *v >= view;
            if !keep {
                task.abort();
            }
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use bytes::Bytes;
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::data::VidCommitment2;

    use super::{PayloadSource, RETRY_DELAY, SourceFetcher};
    use crate::{
        fetch::tests::{payload_and_consensus, view},
        tests::common::utils::ConsensusHarness,
    };

    /// A source that has a payload from its `misses + 1`th answer on, and counts the questions.
    struct Source {
        payload: (VidCommitment2, Vec<u8>),
        misses: usize,
        asked: AtomicUsize,
    }

    impl Source {
        fn new(commitment: VidCommitment2, data: Vec<u8>, misses: usize) -> Arc<Self> {
            Arc::new(Self {
                payload: (commitment, data),
                misses,
                asked: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl PayloadSource for Source {
        async fn payload(&self, commitment: VidCommitment2) -> anyhow::Result<Option<Bytes>> {
            let asked = self.asked.fetch_add(1, Ordering::Relaxed);
            let (held, data) = &self.payload;
            Ok((asked >= self.misses && *held == commitment).then(|| Bytes::from(data.clone())))
        }
    }

    fn fetcher(source: Arc<Source>) -> SourceFetcher<TestTypes> {
        SourceFetcher::new(Some(source))
    }

    fn request(
        fetcher: &mut SourceFetcher<TestTypes>,
        commitment: VidCommitment2,
        harness: &ConsensusHarness,
    ) {
        fetcher.request(
            view(),
            commitment,
            &harness.consensus,
            &harness.membership_coordinator,
        );
    }

    /// The source is asked again until it has the payload, which is yielded once it re-commits.
    #[tokio::test]
    async fn the_source_is_asked_until_it_has_the_payload() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let source = Source::new(commitment, bytes, 2);
        let mut fetcher = fetcher(source.clone());

        request(&mut fetcher, commitment, &harness);
        let obtained = fetcher.next().await.expect("the source has it in the end");
        assert_eq!(obtained.payload_commitment, commitment);
        assert_eq!(source.asked.load(Ordering::Relaxed), 3);
    }

    /// The source is asked less and less often while it does not have the payload.
    #[tokio::test(start_paused = true)]
    async fn asking_backs_off() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let source = Source::new(commitment, bytes, usize::MAX);
        let mut fetcher = fetcher(source.clone());

        request(&mut fetcher, commitment, &harness);
        // Asked at 0, 0.5, 1.5, 3.5, 7.5, 12.5 and 17.5 seconds.
        let yielded = tokio::time::timeout(Duration::from_secs(20), fetcher.next()).await;
        assert!(yielded.is_err(), "nothing is yielded");
        assert_eq!(source.asked.load(Ordering::Relaxed), 7);
    }

    /// A payload that does not re-commit is not yielded, and the source is asked again.
    #[tokio::test]
    async fn a_payload_that_does_not_recommit_is_asked_again() {
        let (mut bytes, commitment, harness) = payload_and_consensus().await;
        bytes.push(0);
        let source = Source::new(commitment, bytes, 0);
        let mut fetcher = fetcher(source.clone());

        request(&mut fetcher, commitment, &harness);
        let yielded = tokio::time::timeout(RETRY_DELAY * 3, fetcher.next()).await;
        assert!(yielded.is_err(), "nothing is yielded");
        assert!(source.asked.load(Ordering::Relaxed) >= 2);
    }

    /// A payload being asked for is not asked for again.
    #[tokio::test]
    async fn a_payload_is_asked_for_once() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let source = Source::new(commitment, bytes, 0);
        let mut fetcher = fetcher(source.clone());

        request(&mut fetcher, commitment, &harness);
        request(&mut fetcher, commitment, &harness);
        assert!(fetcher.next().await.is_some());
        assert!(fetcher.next().await.is_none());
        assert_eq!(source.asked.load(Ordering::Relaxed), 1);
    }

    /// Without a source nothing is asked for.
    #[tokio::test]
    async fn without_a_source_nothing_is_asked() {
        let (_, commitment, harness) = payload_and_consensus().await;
        let mut fetcher = SourceFetcher::<TestTypes>::new(None);

        request(&mut fetcher, commitment, &harness);
        assert!(fetcher.asking.is_empty());
        assert!(fetcher.next().await.is_none());
    }

    /// A timeout, a decide past the view, and the payload arriving otherwise each stop the asking,
    /// after which the payload can be asked for again.
    #[tokio::test]
    async fn asking_stops_on_a_timeout_a_decide_or_the_payload() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let stops: [fn(&mut SourceFetcher<TestTypes>, VidCommitment2); 3] = [
            |fetcher, _| fetcher.view_timed_out(),
            |fetcher, _| fetcher.gc(view() + 1),
            |fetcher, commitment| fetcher.obtained(view(), commitment),
        ];
        for stop in stops {
            let mut fetcher = fetcher(Source::new(commitment, bytes.clone(), usize::MAX));
            request(&mut fetcher, commitment, &harness);
            stop(&mut fetcher, commitment);
            assert!(fetcher.next().await.is_none());
            assert!(fetcher.asking.is_empty());

            request(&mut fetcher, commitment, &harness);
            assert_eq!(fetcher.asking.len(), 1);
        }
    }

    /// A decide keeps asking for the decided block's own payload, which its children still need.
    #[tokio::test]
    async fn a_decide_keeps_asking_for_its_own_payload() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let mut fetcher = fetcher(Source::new(commitment, bytes, usize::MAX));

        request(&mut fetcher, commitment, &harness);
        fetcher.gc(view());
        assert!(fetcher.asking.contains_key(&(view(), commitment)));
    }
}
