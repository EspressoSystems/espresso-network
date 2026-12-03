//! A decide carries one VID share entry per decided leaf, in the order of the
//! leaves: this node's share of the leaf's block when it holds one, and `None`
//! when it holds none or holds a share of another proposal for the same view.

use committable::{Commitment, Committable};
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{Leaf2, VidCommitment, VidCommitment2, VidDisperseShare2},
    message::Proposal as SignedProposal,
    signature_key::BLSPubKey,
    traits::signature_key::{SchemeId, SignatureKey},
};

use crate::{
    consensus::{ConsensusInput, ConsensusOutput},
    helpers::proposal_commitment,
    message::ProposalMessage,
    outbox::Outbox,
    tests::common::{
        assertions::node_index_for_key,
        harness::TestHarness,
        utils::{ConsensusHarness, TestData, TestView},
    },
};

/// Three views decided together: each leaf's entry is this node's share of
/// that leaf's view.
#[tokio::test]
async fn decide_pairs_each_leaf_with_this_nodes_share_of_it() {
    let test_data = TestData::new(3).await;
    let (index, key) = non_leader(&test_data);
    let mut harness = ConsensusHarness::new(index).await;

    for view in &test_data.views {
        harness
            .apply_pair(view.proposal_input_consensus(&key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
    }
    let last = &test_data.views[2];
    harness.apply(last.cert1_input()).await;
    harness.apply(last.cert2_input()).await;

    let decides = decides(harness.outputs());
    assert_eq!(
        decides.iter().map(|d| d.views.clone()).collect::<Vec<_>>(),
        [vec![3, 2, 1]],
        "setup: one decide of views 3, 2 and 1"
    );
    let decide = &decides[0];
    assert_eq!(
        decide.share_count,
        decide.views.len(),
        "one share entry per leaf"
    );
    for (position, view) in decide.views.iter().enumerate() {
        let expected = test_data.views[(*view - 1) as usize].vid_share_for(&key);
        assert_eq!(
            decide.shares[position].as_ref(),
            Some(&expected),
            "entry {position} is this node's share of view {view}"
        );
    }
}

/// A leaf decided without this node's share (its proposal was adopted on
/// the certificates) has `None` at its position; the others have the share.
#[tokio::test]
async fn leaf_decided_without_this_nodes_share_has_no_share_entry() {
    let test_data = TestData::new(3).await;
    let (index, key) = non_leader(&test_data);
    let mut harness = ConsensusHarness::new(index).await;

    // View 1's share never arrives, only its proposal.
    let (first_proposal, _first_share) = test_data.views[0].proposal_input_consensus(&key);
    harness.apply(first_proposal).await;
    harness
        .apply(test_data.views[0].block_reconstructed_input())
        .await;
    for view in &test_data.views[1..] {
        harness
            .apply_pair(view.proposal_input_consensus(&key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
    }
    let last = &test_data.views[2];
    harness.apply(last.cert1_input()).await;
    harness.apply(last.cert2_input()).await;

    let decides = decides(harness.outputs());
    assert_eq!(
        decides.iter().map(|d| d.views.clone()).collect::<Vec<_>>(),
        [vec![3, 2, 1]],
        "setup: one decide of views 3, 2 and 1"
    );
    let decide = &decides[0];
    assert_eq!(decide.share_count, 3, "one share entry per leaf");
    assert_eq!(
        decide.has_share,
        [true, true, false],
        "views 3 and 2 carry a share, view 1 none"
    );
    for (position, view) in [(0, &test_data.views[2]), (1, &test_data.views[1])] {
        assert_eq!(
            decide.shares[position].as_ref(),
            Some(&view.vid_share_for(&key)),
            "entry {position} is this node's share of view {}",
            view.view_number
        );
    }
}

/// The leader of view 1 equivocates: this node holds its share of a rival
/// proposal, while the network certifies and decides the other one, A. The
/// decided view-1 leaf is A and has `None`; view 2's leaf has the share.
#[tokio::test]
async fn leaf_whose_held_share_is_of_a_rival_proposal_has_no_share_entry() {
    let test_data = TestData::new(2).await;
    let (a, child) = (&test_data.views[0], &test_data.views[1]);
    let (index, key) = non_leader(&test_data);
    let mut harness = ConsensusHarness::new(index).await;

    harness.apply_pair(rival(a, &key)).await;
    harness
        .apply_pair(child.proposal_input_consensus(&key))
        .await;
    // A peer answers the fetch for view 2's parent, A.
    harness
        .apply(ConsensusInput::FetchedProposal(a.proposal_message()))
        .await;
    harness.apply(a.block_reconstructed_input()).await;
    harness.apply(child.block_reconstructed_input()).await;
    harness.apply(child.cert1_input()).await;
    harness.apply(child.cert2_input()).await;

    let decides = decides(harness.outputs());
    assert_eq!(
        decides.iter().map(|d| d.views.clone()).collect::<Vec<_>>(),
        [vec![2, 1]],
        "setup: one decide of views 2 and 1"
    );
    let decide = &decides[0];
    assert_eq!(
        decide.commits[1],
        proposal_commitment(&a.proposal.data),
        "setup: view 1 decided A, not the rival"
    );
    assert_eq!(decide.share_count, 2, "one share entry per leaf");
    assert_eq!(
        decide.has_share,
        [true, false],
        "view 2 carries a share; view 1 none, as the held share is the rival's"
    );
    assert_eq!(
        decide.shares[0].as_ref(),
        Some(&child.vid_share_for(&key)),
        "entry 0 is this node's share of view 2"
    );
}

/// The genesis decide a coordinator emits on start carries one `None` entry.
#[tokio::test]
async fn genesis_decide_has_one_empty_share_entry() {
    let mut harness = TestHarness::new(0).await;
    harness.seed_genesis();
    let coordinator = harness.coordinator_mut();
    coordinator.start();

    let decides = decides(coordinator.outbox());
    assert_eq!(
        decides.iter().map(|d| d.views.clone()).collect::<Vec<_>>(),
        [vec![0]],
        "setup: start decides genesis"
    );
    assert_eq!(decides[0].share_count, 1, "one share entry per leaf");
    assert_eq!(decides[0].has_share, [false], "genesis carries no share");
}

/// What a `LeafDecided` output says.
struct Decide {
    /// The views of the decided leaves, in output order.
    views: Vec<u64>,
    /// The commitments of the decided leaves, in output order.
    commits: Vec<Commitment<Leaf2<TestTypes>>>,
    /// The number of share entries.
    share_count: usize,
    /// Whether each share entry holds a share.
    has_share: Vec<bool>,
    /// The share entries, in output order.
    shares: Vec<Option<VidDisperseShare2<TestTypes>>>,
}

fn decides(outputs: &Outbox<ConsensusOutput<TestTypes>>) -> Vec<Decide> {
    outputs
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::LeafDecided {
                leaves, vid_shares, ..
            } => Some(Decide {
                views: leaves.iter().map(|leaf| *leaf.view_number()).collect(),
                commits: leaves.iter().map(|leaf| leaf.commit()).collect(),
                share_count: vid_shares.len(),
                has_share: vid_shares.iter().map(Option::is_some).collect(),
                shares: vid_shares.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// A node that leads none of `test_data`'s views, and its key.
fn non_leader(test_data: &TestData) -> (u64, BLSPubKey) {
    let leaders: Vec<u64> = test_data
        .views
        .iter()
        .map(|v| node_index_for_key(&v.leader_public_key))
        .collect();
    let index = (0..10)
        .find(|i| !leaders.contains(i))
        .expect("ten nodes, at most three leaders");
    (
        index,
        BLSPubKey::generated_from_seed_indexed([0; 32], index).0,
    )
}

/// The inputs that deliver another proposal for `a`'s view, from the same
/// leader and epoch, with `node`'s share of it. The share is made up:
/// consensus takes shares as already verified, and only its pairing key
/// matters here.
fn rival(a: &TestView, node: &BLSPubKey) -> (ConsensusInput<TestTypes>, ConsensusInput<TestTypes>) {
    let mut rival = a.proposal.data.clone();
    let payload = VidCommitment2::default();
    rival.block_header.payload_commitment = VidCommitment::V2(payload);
    let signature = <BLSPubKey as SignatureKey>::sign(
        &a.leader_private_key,
        proposal_commitment(&rival).as_ref(),
        SchemeId::Bls,
    )
    .expect("sign the rival");
    let mut share = a.vid_share_for(node);
    share.payload_commitment = payload;
    (
        ConsensusInput::Proposal(
            a.leader_public_key,
            ProposalMessage::validated(SignedProposal::new(rival, signature)),
        ),
        ConsensusInput::VidShare(share),
    )
}
