pub mod source;

use std::collections::{HashMap, HashSet};

use hotshot_types::{
    data::{EpochNumber, VidCommitment2, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    signer::Signer,
    traits::{
        BlockPayload,
        block_contents::{BlockHeader, EncodeBytes},
        node_implementation::NodeType,
        signature_key::SignatureKey,
    },
    vid::avidm_gf2::AvidmGf2Param,
    vote::HasViewNumber,
};
use tokio::task::JoinSet;
use tracing::{debug, error, warn};

use crate::{
    consensus::Consensus,
    message::{
        MessageType, Validated,
        fetch::Request,
        payload::{
            PayloadFetchMessage, PayloadFetchResponse, PayloadRequestBody, PayloadResponseBody,
        },
    },
    vid::{ObtainedPayload, expected_vid_param, matches_commitment},
};

/// The requesting half of payload recovery.
pub struct Fetcher<T: NodeType> {
    signer: Signer<T>,

    /// Outstanding fetches.
    requested: HashMap<(ViewNumber, VidCommitment2), Fetch<T::SignatureKey>>,

    /// Verifications of received payloads, surfaced by [`Fetcher::next`].
    tasks: JoinSet<Option<ObtainedPayload<T>>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Retry {
    NewRound,
    SameRound,
}

/// The peers one fetch has involved.
///
/// `asked` decides who not to draw again, and a new round forgets it.
/// `pending` is who still owes us an answer, and outlives the round.
struct Fetch<K> {
    asked: HashSet<K>,
    pending: HashSet<K>,
}

impl<K> Default for Fetch<K> {
    fn default() -> Self {
        Self {
            asked: HashSet::new(),
            pending: HashSet::new(),
        }
    }
}

impl<T: NodeType> Fetcher<T> {
    pub fn new(signer: Signer<T>) -> Self {
        Self {
            signer,
            requested: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    pub async fn next(&mut self) -> Option<ObtainedPayload<T>> {
        loop {
            match self.tasks.join_next().await? {
                Ok(Some(out)) => return Some(out),
                Ok(None) => {},
                Err(err) => {
                    if err.is_panic() {
                        error!(%err, "fetched payload verification panicked");
                    }
                },
            }
        }
    }

    pub fn request(
        &mut self,
        view: ViewNumber,
        commitment: VidCommitment2,
        retry: Retry,
        consensus: &Consensus<T>,
        membership: &EpochMembershipCoordinator<T>,
    ) -> Option<(T::SignatureKey, MessageType<T, Validated>)> {
        let Some(target) = self.select_peer(view, commitment, retry, consensus, membership) else {
            warn!(%view, "no peer to fetch the payload from");
            return None;
        };

        let fetch = self.requested.entry((view, commitment)).or_default();

        fetch.asked.insert(target.clone());
        fetch.pending.insert(target.clone());

        let request = Request::new(view, PayloadRequestBody);
        Some((
            target,
            MessageType::PayloadFetch(PayloadFetchMessage::Req(request)),
        ))
    }

    pub fn response(
        &mut self,
        response: PayloadFetchResponse,
        sender: &T::SignatureKey,
        consensus: &Consensus<T>,
        membership: &EpochMembershipCoordinator<T>,
    ) -> Vec<VidCommitment2> {
        let view = response.view_number();
        match response.into_body() {
            PayloadResponseBody::NotAvailable | PayloadResponseBody::TooLarge => {
                let refused = self.refused(view, sender);
                if refused.is_empty() {
                    warn!(%view, %sender, "payload refusal from unexpected peer");
                }
                refused
            },
            PayloadResponseBody::Payload {
                commitment: payload_commitment,
                data,
            } => {
                // A request names only the view, and a peer that kept another
                // proposal's payload for it answers with that one. That is no
                // answer to what was asked, so it counts as a refusal.
                if !self
                    .requested
                    .get(&(view, payload_commitment))
                    .is_some_and(|fetch| fetch.pending.contains(sender))
                {
                    let refused = self.refused(view, sender);
                    if refused.is_empty() {
                        warn!(%view, %sender, "payload response from unexpected peer");
                    } else {
                        debug!(%view, %sender, "payload response for another payload than asked");
                    }
                    return refused;
                }

                let Some(proposal) = consensus.proposal_with_payload(view, payload_commitment)
                else {
                    warn!(%view, "payload response does not match a proposal's commitment");
                    return Vec::new();
                };

                if consensus.is_reconstructed(view, payload_commitment) {
                    debug!(%view, "payload already obtained; dropping the response");
                    if let Some(fetch) = self.requested.get_mut(&(view, payload_commitment)) {
                        fetch.pending.remove(sender);
                    }
                    return Vec::new();
                }

                if let Some(fetch) = self.requested.get_mut(&(view, payload_commitment)) {
                    fetch.pending.remove(sender);
                }

                let Some(check) = Check::new(
                    view,
                    proposal.epoch,
                    payload_commitment,
                    proposal.block_header.metadata().clone(),
                    membership,
                ) else {
                    warn!(%view, "no VID param for fetched payload; dropping");
                    return Vec::new();
                };

                self.tasks.spawn_blocking(move || check.verify(&data));

                Vec::new()
            },
        }
    }

    /// Drop the fetches for views before `view`, that of a block just decided.
    ///
    /// The decided block's own fetch stays: the payload of the newest decided
    /// block is still needed to vote on its children, and a decide can follow
    /// the request at once.
    pub fn gc(&mut self, view: ViewNumber) {
        self.requested.retain(|(v, _), _| *v >= view);
    }

    /// `sender` answered a request at `view` without the payload asked for.
    ///
    /// Every payload pending from it at `view` counts as refused, not only the
    /// one it answered: a peer serves one block per view (`Server::blocks`), so
    /// one that refuses or sends another payload has none of the others either.
    /// Returns those payloads, which are the ones worth asking another peer for.
    fn refused(&mut self, view: ViewNumber, sender: &T::SignatureKey) -> Vec<VidCommitment2> {
        self.requested
            .iter_mut()
            .filter(|((asked_view, _), _)| *asked_view == view)
            .filter_map(|((_, commitment), fetch)| {
                fetch.pending.remove(sender).then_some(*commitment)
            })
            .collect()
    }

    fn select_peer(
        &mut self,
        view: ViewNumber,
        payload_commitment: VidCommitment2,
        retry: Retry,
        consensus: &Consensus<T>,
        membership: &EpochMembershipCoordinator<T>,
    ) -> Option<T::SignatureKey> {
        use rand::seq::IteratorRandom;

        let epoch = consensus
            .proposal_with_payload(view, payload_commitment)?
            .epoch;
        let membership = membership.stake_table_for_epoch(epoch).ok()?;

        let mut rng = rand::thread_rng();
        let mut fetch = self.requested.get_mut(&(view, payload_commitment));
        let me = self.signer.id(Some(epoch));

        let draw = |fetch: Option<&Fetch<T::SignatureKey>>, rng: &mut _| {
            membership
                .stake_table()
                .map(|peer| T::SignatureKey::public_key(&peer.stake_table_entry))
                .filter(|peer| peer != me && fetch.is_none_or(|fetch| !fetch.asked.contains(peer)))
                .choose(rng)
        };

        if let Some(peer) = draw(fetch.as_deref(), &mut rng) {
            return Some(peer);
        }

        if retry == Retry::SameRound {
            return None;
        }

        let fetch = fetch.as_mut()?;
        fetch.asked.clear();

        draw(None, &mut rng)
    }
}

/// What a fetched payload of the block proposed in `view` must match, from the block's proposal.
#[derive(Clone)]
struct Check<T: NodeType> {
    view: ViewNumber,
    epoch: EpochNumber,
    commitment: VidCommitment2,
    param: AvidmGf2Param,
    metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
}

impl<T: NodeType> Check<T> {
    /// The check of a payload with commitment `commitment`, if this node has the stake table of
    /// `epoch`.
    fn new(
        view: ViewNumber,
        epoch: EpochNumber,
        commitment: VidCommitment2,
        metadata: <T::BlockPayload as BlockPayload<T>>::Metadata,
        membership: &EpochMembershipCoordinator<T>,
    ) -> Option<Self> {
        Some(Self {
            view,
            epoch,
            commitment,
            param: expected_vid_param(membership, epoch)?,
            metadata,
        })
    }

    /// The payload `data` encodes, if it matches the commitment.
    ///
    /// Re-commits the payload, so it blocks for a while.
    fn verify(self, data: &[u8]) -> Option<ObtainedPayload<T>> {
        if !matches_commitment(
            self.view,
            &self.param,
            &self.metadata.encode(),
            data,
            &self.commitment,
        ) {
            return None;
        }
        let payload = T::BlockPayload::from_bytes(data, &self.metadata);
        let tx_commitments = payload.transaction_commitments(&self.metadata);
        Some(ObtainedPayload {
            view: self.view,
            epoch: self.epoch,
            payload_commitment: self.commitment,
            payload,
            metadata: self.metadata,
            tx_commitments,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use hotshot_example_types::{
        block_types::{TestBlockHeader, TestBlockPayload, TestMetadata, TestTransaction},
        node_types::{TEST_VERSIONS, TestTypes},
    };
    use hotshot_types::{
        data::{EpochNumber, Leaf2, VidCommitment, VidCommitment2, ViewNumber, ns_table},
        signature_key::BLSPubKey,
        traits::{block_contents::EncodeBytes, signature_key::SignatureKey},
        vid::avidm_gf2::AvidmGf2Scheme,
    };

    use super::{Fetch, Fetcher, Retry};
    use crate::{
        message::{
            fetch::Response,
            payload::{PayloadFetchResponse, PayloadResponseBody},
        },
        tests::common::{
            signing::test_signer,
            utils::{ConsensusHarness, TestData},
        },
        vid::expected_vid_param,
    };

    fn key(index: u64) -> BLSPubKey {
        BLSPubKey::generated_from_seed_indexed([0; 32], index).0
    }

    pub(super) fn view() -> ViewNumber {
        ViewNumber::new(1)
    }

    /// A payload, and a proposal at view 1 that commits to it.
    ///
    /// The commitment is computed the way a disperser computes it, from the
    /// committee's erasure parameters, so `response` derives the same one from
    /// the proposal and the stake table.
    pub(super) async fn payload_and_consensus() -> (Vec<u8>, VidCommitment2, ConsensusHarness) {
        let mut harness = ConsensusHarness::new(0).await;
        let test_data = TestData::new(1).await;

        let metadata = TestMetadata {
            num_transactions: 1,
        };
        let payload = TestBlockPayload {
            transactions: vec![TestTransaction::new(vec![1, 2, 3])],
        };
        let bytes = payload.encode().to_vec();

        let param = expected_vid_param(&harness.membership_coordinator, EpochNumber::genesis())
            .expect("committee resolves");
        let ns_table = ns_table::parse_ns_table(bytes.len(), &metadata.encode());
        let (commitment, _) = AvidmGf2Scheme::commit(&param, &bytes, ns_table).expect("commit");

        let template = &test_data.views[0];
        let parent_leaf: Leaf2<TestTypes> = template.proposal.data.clone().into();
        let mut proposal = template.proposal.data.clone();
        proposal.block_header = TestBlockHeader::new(
            &parent_leaf,
            VidCommitment::V2(commitment),
            template
                .proposal
                .data
                .block_header
                .builder_commitment
                .clone(),
            metadata,
            TEST_VERSIONS.test.base,
        );

        harness.force_set_proposal(view(), proposal);
        (bytes, commitment, harness)
    }

    fn fetcher_expecting(peer: BLSPubKey, commitment: VidCommitment2) -> Fetcher<TestTypes> {
        let mut fetcher = Fetcher::new(test_signer(
            &BLSPubKey::generated_from_seed_indexed([0; 32], 0).1,
        ));
        fetcher.requested.insert(
            (view(), commitment),
            Fetch {
                asked: HashSet::from([peer]),
                pending: HashSet::from([peer]),
            },
        );
        fetcher
    }

    fn payload_response(commitment: VidCommitment2, data: Vec<u8>) -> PayloadFetchResponse {
        Response::new(view(), PayloadResponseBody::Payload { commitment, data })
    }

    fn accept(
        fetcher: &mut Fetcher<TestTypes>,
        response: PayloadFetchResponse,
        sender: BLSPubKey,
        harness: &ConsensusHarness,
    ) -> bool {
        !fetcher
            .response(
                response,
                &sender,
                &harness.consensus,
                &harness.membership_coordinator,
            )
            .is_empty()
    }

    /// The payload a peer we asked sends, which re-commits to what our own
    /// proposal names, comes back out of the fetcher.
    #[tokio::test]
    async fn a_payload_that_recommits_is_yielded() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let peer = key(1);
        let mut fetcher = fetcher_expecting(peer, commitment);

        assert!(!accept(
            &mut fetcher,
            payload_response(commitment, bytes),
            peer,
            &harness
        ));

        let obtained = fetcher.next().await.expect("payload is verified");
        assert_eq!(obtained.view, view());
        assert_eq!(obtained.payload_commitment, commitment);
    }

    /// Bytes that do not re-commit are dropped, however well-formed the rest
    /// of the response is. Nothing but the commitment vouches for them.
    #[tokio::test]
    async fn a_payload_that_does_not_recommit_is_dropped() {
        let (mut bytes, commitment, harness) = payload_and_consensus().await;
        bytes.push(0);
        let peer = key(1);
        let mut fetcher = fetcher_expecting(peer, commitment);

        accept(
            &mut fetcher,
            payload_response(commitment, bytes),
            peer,
            &harness,
        );

        assert!(fetcher.next().await.is_none());
    }

    /// A peer we did not ask does not get to spend our verification, and does
    /// not get to send us to another peer either.
    #[tokio::test]
    async fn an_unsolicited_payload_is_not_verified() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let mut fetcher = fetcher_expecting(key(1), commitment);

        assert!(!accept(
            &mut fetcher,
            payload_response(commitment, bytes),
            key(2),
            &harness
        ));

        assert!(fetcher.next().await.is_none());
        assert!(
            fetcher
                .requested
                .get(&(view(), commitment))
                .is_some_and(|fetch| fetch.pending.contains(&key(1))),
            "the peer we asked still owes us an answer"
        );
    }

    /// A response naming another commitment than the one asked for is not the
    /// payload we wanted, so it counts as a refusal.
    ///
    /// A request names only the view, and a peer that kept another proposal's
    /// payload for it answers with that one. Waiting on it would stall the fetch,
    /// so another peer is drawn, once: the answer uses up the peer's slot.
    #[tokio::test]
    async fn a_response_for_another_commitment_is_a_refusal() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let peer = key(1);
        let mut fetcher = fetcher_expecting(peer, commitment);

        assert!(accept(
            &mut fetcher,
            payload_response(VidCommitment2::default(), bytes.clone()),
            peer,
            &harness
        ));
        assert!(
            !fetcher
                .requested
                .get(&(view(), commitment))
                .is_some_and(|fetch| fetch.pending.contains(&peer)),
            "the peer no longer owes us an answer"
        );
        assert!(!accept(
            &mut fetcher,
            payload_response(VidCommitment2::default(), bytes),
            peer,
            &harness
        ));

        assert!(fetcher.next().await.is_none());
    }

    /// Answering consumes the peer's slot, so one request buys one
    /// verification and a peer cannot keep sending payloads to verify.
    #[tokio::test]
    async fn answering_consumes_the_peers_slot() {
        let (bytes, commitment, harness) = payload_and_consensus().await;
        let peer = key(1);
        let mut fetcher = fetcher_expecting(peer, commitment);

        accept(
            &mut fetcher,
            payload_response(commitment, bytes.clone()),
            peer,
            &harness,
        );
        accept(
            &mut fetcher,
            payload_response(commitment, bytes),
            peer,
            &harness,
        );

        assert!(fetcher.next().await.is_some());
        assert!(
            fetcher.next().await.is_none(),
            "the second response was not verified"
        );
    }

    /// The draw excludes this node and everyone this fetch already asked, so
    /// a peer that stays silent is not drawn again while the round lasts.
    #[tokio::test]
    async fn the_draw_excludes_this_node_and_the_peers_already_asked() {
        let (_, commitment, harness) = payload_and_consensus().await;
        let mut fetcher = Fetcher::new(test_signer(
            &BLSPubKey::generated_from_seed_indexed([0; 32], 0).1,
        ));
        let mut drawn = HashSet::new();

        // Ten committee members, one of them us.
        for _ in 0..9 {
            let peer = fetcher
                .select_peer(
                    view(),
                    commitment,
                    Retry::SameRound,
                    &harness.consensus,
                    &harness.membership_coordinator,
                )
                .expect("a peer this round has not asked");
            assert!(peer != key(0), "never ourselves");
            assert!(drawn.insert(peer), "never the same peer twice");
            fetcher
                .requested
                .entry((view(), commitment))
                .or_default()
                .asked
                .insert(peer);
        }
        assert_eq!(drawn.len(), 9);
    }

    /// Once every peer has been asked the round is over, and only the
    /// periodic retry may start another one. A refusal must not, or peers
    /// refusing at message speed would keep the draw going round the
    /// committee.
    #[tokio::test]
    async fn only_a_new_round_starts_the_draw_over() {
        let (_, commitment, harness) = payload_and_consensus().await;
        let mut fetcher = Fetcher::new(test_signer(
            &BLSPubKey::generated_from_seed_indexed([0; 32], 0).1,
        ));
        let everyone: HashSet<BLSPubKey> = (1..10).map(key).collect();
        fetcher.requested.insert(
            (view(), commitment),
            Fetch {
                asked: everyone.clone(),
                pending: HashSet::new(),
            },
        );

        assert!(
            fetcher
                .select_peer(
                    view(),
                    commitment,
                    Retry::SameRound,
                    &harness.consensus,
                    &harness.membership_coordinator,
                )
                .is_none(),
            "the round is exhausted"
        );

        let peer = fetcher
            .select_peer(
                view(),
                commitment,
                Retry::NewRound,
                &harness.consensus,
                &harness.membership_coordinator,
            )
            .expect("a new round draws again");
        assert!(everyone.contains(&peer));
        assert!(
            fetcher.requested[&(view(), commitment)].asked.is_empty(),
            "the new round forgot who was asked"
        );
    }

    /// A decide keeps the fetch of the decided block's own payload, which its
    /// children still need, and drops those of earlier views.
    #[tokio::test]
    async fn gc_keeps_the_fetch_of_the_decided_view() {
        let (_, commitment, _harness) = payload_and_consensus().await;
        let mut fetcher = fetcher_expecting(key(1), commitment);
        let earlier = ViewNumber::new(view().u64() - 1);
        fetcher
            .requested
            .insert((earlier, commitment), Fetch::default());

        fetcher.gc(view());

        assert!(fetcher.requested.contains_key(&(view(), commitment)));
        assert!(!fetcher.requested.contains_key(&(earlier, commitment)));
    }

    /// Only a peer that owes us an answer sends us to another one, and only
    /// once: refusing spends the slot, so a peer cannot repeat it to keep the
    /// draw going round the committee.
    #[tokio::test]
    async fn only_a_peer_we_asked_redraws_and_only_once() {
        let (_, commitment, harness) = payload_and_consensus().await;
        let peer = key(1);
        let mut fetcher = fetcher_expecting(peer, commitment);
        let refusal = || Response::new(view(), PayloadResponseBody::NotAvailable);

        assert!(!accept(&mut fetcher, refusal(), key(2), &harness));
        assert!(accept(&mut fetcher, refusal(), peer, &harness));
        assert!(
            !accept(&mut fetcher, refusal(), peer, &harness),
            "the slot was spent by the first refusal"
        );
        assert!(
            fetcher
                .requested
                .get(&(view(), commitment))
                .is_some_and(|fetch| fetch.asked.contains(&peer)),
            "a spent peer is still not drawn again"
        );
    }
}
