use std::{marker::PhantomData, time::Duration};

use committable::{Commitment, CommitmentBoundsArkless, Committable};
use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    message::Proposal as SignedProposal,
    signature_key::BLSPubKey,
    simple_certificate::{TimeoutEvidence, UpgradeCertificate2},
    traits::signature_key::{SchemeId, SignatureKey},
    vote::HasViewNumber,
};

use crate::{
    helpers::{proposal_commitment, test_timeout_epoch_lock, test_upgrade_lock},
    message::{Certificate1, Proposal, ProposalMessage},
    proposal::{
        MalformedProposal, ProposalValidator, ValidationError, epoch_matches_height,
        justify_qc_matches_parent, next_epoch_justify_qc_matches_parent, state_cert_matches_parent,
        view_change_evidence_matches_parent,
    },
    tests::common::utils::{
        TestData, build_timeout_cert3_with_lock, epoch_length, mock_membership_with_num_nodes,
    },
    upgrade::expected_upgrade_data,
};

const EPOCH_HEIGHT: u64 = 10;

/// The last proposal of a short epoch-aware chain, with a correct epoch.
async fn epoch_aware_proposal(epoch_height: u64) -> Proposal<TestTypes> {
    let data = TestData::new_with_epoch_height(3, epoch_height).await;
    data.views.last().expect("a view").proposal.data.clone()
}

/// Blocks 1 to 21, so the chain crosses the epoch-1 and epoch-2 boundaries.
async fn chain_crossing_epoch_boundaries() -> Vec<Proposal<TestTypes>> {
    let data = TestData::new_with_epoch_height(21, EPOCH_HEIGHT).await;
    data.views.iter().map(|v| v.proposal.data.clone()).collect()
}

fn at_block(proposals: &[Proposal<TestTypes>], block_number: u64) -> Proposal<TestTypes> {
    proposals
        .iter()
        .find(|p| p.block_header.block_number == block_number)
        .unwrap_or_else(|| panic!("chain reaches block {block_number}"))
        .clone()
}

fn rejects(proposal: &Proposal<TestTypes>, epoch_height: u64, expected_epoch: u64) {
    match epoch_matches_height(proposal, epoch_length(epoch_height)) {
        Err(MalformedProposal::Epoch {
            expected, claimed, ..
        }) => {
            assert_eq!(expected, EpochNumber::new(expected_epoch));
            assert_eq!(claimed, proposal.epoch);
        },
        other => panic!(
            "expected MalformedProposal::Epoch for block {} claiming epoch {}, got {other:?}",
            proposal.block_header.block_number, proposal.epoch,
        ),
    }
}

#[tokio::test]
async fn epoch_matching_its_block_number_is_accepted() {
    let proposal = epoch_aware_proposal(EPOCH_HEIGHT).await;
    assert!(epoch_matches_height(&proposal, epoch_length(EPOCH_HEIGHT)).is_ok());
}

#[tokio::test]
async fn epoch_disagreeing_with_its_block_number_is_rejected() {
    let proposal = epoch_aware_proposal(EPOCH_HEIGHT).await;
    let correct = proposal.epoch;

    for claimed in [correct + 1, EpochNumber::new(correct.saturating_sub(1))] {
        let mut tampered = proposal.clone();
        tampered.epoch = claimed;
        rejects(&tampered, EPOCH_HEIGHT, *correct);
    }
}

/// Every block of a chain that crosses epoch boundaries carries the epoch its
/// height falls in, so the check never rejects an honest proposal — including
/// the last block of an epoch and the first block of the next one, which is
/// also where a proposal must carry `next_epoch_justify_qc`.
#[tokio::test]
async fn no_block_of_a_chain_crossing_epoch_boundaries_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    assert!(
        proposals
            .iter()
            .any(|p| p.block_header.block_number > 2 * EPOCH_HEIGHT),
        "chain must cross two epoch boundaries",
    );

    for proposal in &proposals {
        assert!(
            epoch_matches_height(proposal, epoch_length(EPOCH_HEIGHT)).is_ok(),
            "block {} claims epoch {}",
            proposal.block_header.block_number,
            proposal.epoch,
        );
    }
}

/// The last block of an epoch belongs to that epoch, not to the next one. This
/// is the one height where the epoch is not `block_number / epoch_height + 1`,
/// and the height at which the proposer's own rule flips, so an off-by-one on
/// either side shows up here and nowhere else.
#[tokio::test]
async fn an_epoch_ends_with_the_block_that_is_a_multiple_of_its_height() {
    let proposals = chain_crossing_epoch_boundaries().await;

    let mut last_of_epoch = at_block(&proposals, EPOCH_HEIGHT);
    assert_eq!(last_of_epoch.epoch, EpochNumber::new(1));
    last_of_epoch.epoch = EpochNumber::new(2);
    rejects(&last_of_epoch, EPOCH_HEIGHT, 1);

    let mut first_of_epoch = at_block(&proposals, EPOCH_HEIGHT + 1);
    assert_eq!(first_of_epoch.epoch, EpochNumber::new(2));
    first_of_epoch.epoch = EpochNumber::new(1);
    rejects(&first_of_epoch, EPOCH_HEIGHT, 2);
}

/// Block zero is in epoch one rather than before epoch one, so it names an
/// epoch like any other height and is checked like any other height.
#[tokio::test]
async fn epoch_of_block_zero_is_checked() {
    let mut proposal = epoch_aware_proposal(EPOCH_HEIGHT).await;
    proposal.block_header.block_number = 0;

    proposal.epoch = EpochNumber::genesis();
    assert!(epoch_matches_height(&proposal, epoch_length(EPOCH_HEIGHT)).is_ok());

    proposal.epoch = EpochNumber::new(u64::MAX);
    rejects(&proposal, EPOCH_HEIGHT, *EpochNumber::genesis());
}

/// The validator rejects a mismatching epoch before it looks a leader up in the
/// committee that field names.
///
/// The claimed epoch is zero, which precedes the membership's first epoch, so
/// no stake table resolves for it: were the check to run after
/// `Validator::signature`, the validator would report `NoMembershipForEpoch`
/// instead, having already reached the coordinator with an epoch the proposer
/// chose.
#[tokio::test]
async fn epoch_is_checked_before_the_leader_is_resolved() {
    let data = TestData::new_with_epoch_height(3, EPOCH_HEIGHT).await;
    let mut tampered = data.views.last().expect("a view").proposal.clone();
    tampered.data.epoch = EpochNumber::new(0);

    let (public_key, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let (membership, _storage, _client) =
        mock_membership_with_num_nodes(10, EPOCH_HEIGHT, public_key);
    let mut validator = ProposalValidator::new(
        membership,
        epoch_length(EPOCH_HEIGHT),
        test_upgrade_lock(),
        None,
    );

    validator.validate(ProposalMessage::unchecked(tampered));
    let result = validator.next().await.expect("a validation result");

    assert!(
        matches!(
            result,
            Err(ValidationError::Malformed(MalformedProposal::Epoch { .. }))
        ),
        "expected MalformedProposal::Epoch, got {:?}",
        result.map(|_| ())
    );
}

fn rejects_justify_qc_epoch(
    proposal: &Proposal<TestTypes>,
    epoch_height: u64,
    expected_epoch: u64,
) {
    match justify_qc_matches_parent(proposal, epoch_length(epoch_height)) {
        Err(MalformedProposal::JustifyQcEpoch {
            expected, claimed, ..
        }) => {
            assert_eq!(expected, EpochNumber::new(expected_epoch));
            assert_eq!(Some(claimed), proposal.justify_qc.data.epoch);
        },
        other => panic!(
            "expected MalformedProposal::JustifyQcEpoch for block {}, got {other:?}",
            proposal.block_header.block_number,
        ),
    }
}

/// Every proposal of a chain that crosses epoch boundaries carries a justify QC
/// for the block below it, in that block's epoch, so the check never rejects an
/// honest proposal.
#[tokio::test]
async fn no_justify_qc_of_a_chain_crossing_epoch_boundaries_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;

    for proposal in &proposals {
        assert!(
            justify_qc_matches_parent(proposal, epoch_length(EPOCH_HEIGHT)).is_ok(),
            "block {} has a justify_qc for block {:?} in epoch {:?}",
            proposal.block_header.block_number,
            proposal.justify_qc.data.block_number,
            proposal.justify_qc.data.epoch,
        );
    }
}

/// A justify QC naming any epoch other than its own block's is rejected,
/// whichever side it errs on. The epoch it names is the one whose committee
/// certifies the parent, so a stale epoch is a stale committee.
#[tokio::test]
async fn justify_qc_from_another_epoch_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let proposal = at_block(&proposals, EPOCH_HEIGHT + 5);
    let parent_epoch = proposal.justify_qc.data.epoch.expect("an epoch");
    assert_eq!(parent_epoch, EpochNumber::new(2));

    for claimed in [
        parent_epoch + 1,
        EpochNumber::new(parent_epoch.saturating_sub(1)),
    ] {
        let mut tampered = proposal.clone();
        tampered.justify_qc.data.epoch = Some(claimed);
        rejects_justify_qc_epoch(&tampered, EPOCH_HEIGHT, *parent_epoch);
    }
}

/// The first proposal of an epoch chains off the last block of the previous one,
/// so its justify QC names the *previous* epoch — not the proposal's own. This
/// is the case a rule of "the justify QC's epoch is the proposal's epoch" would
/// wrongly reject, and the one where claiming the proposal's own epoch must
/// still be caught.
#[tokio::test]
async fn first_proposal_of_an_epoch_carries_a_justify_qc_from_the_previous_epoch() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let first_of_epoch = at_block(&proposals, EPOCH_HEIGHT + 1);
    assert_eq!(first_of_epoch.epoch, EpochNumber::new(2));
    assert_eq!(
        first_of_epoch.justify_qc.data.epoch,
        Some(EpochNumber::new(1))
    );
    assert!(justify_qc_matches_parent(&first_of_epoch, epoch_length(EPOCH_HEIGHT)).is_ok());

    let mut tampered = first_of_epoch.clone();
    tampered.justify_qc.data.epoch = Some(tampered.epoch);
    rejects_justify_qc_epoch(&tampered, EPOCH_HEIGHT, 1);
}

/// A justify QC must certify the block below the proposal. It names its epoch
/// and block number together, so one that has passed the epoch check and names
/// no block does not describe a parent at all.
#[tokio::test]
async fn justify_qc_certifying_another_block_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let proposal = at_block(&proposals, EPOCH_HEIGHT + 5);
    let parent_block = proposal.block_header.block_number - 1;
    assert_eq!(proposal.justify_qc.data.block_number, Some(parent_block));

    for claimed in [proposal.block_header.block_number, parent_block - 1] {
        let mut tampered = proposal.clone();
        tampered.justify_qc.data.block_number = Some(claimed);
        match justify_qc_matches_parent(&tampered, epoch_length(EPOCH_HEIGHT)) {
            Err(MalformedProposal::JustifyQcBlockNumber {
                expected,
                claimed: reported,
                ..
            }) => {
                assert_eq!(expected, parent_block);
                assert_eq!(reported, claimed);
            },
            other => panic!("expected MalformedProposal::JustifyQcBlockNumber, got {other:?}"),
        }
    }

    let mut without_block_number = proposal.clone();
    without_block_number.justify_qc.data.block_number = None;
    assert!(matches!(
        justify_qc_matches_parent(&without_block_number, epoch_length(EPOCH_HEIGHT)),
        Err(MalformedProposal::JustifyQcWithoutBlockNumber(_))
    ));
}

/// Every proposal of a chain that crosses epoch boundaries carries either no
/// state_cert, or the genuine one at exactly the block whose justify_qc is
/// an epoch root, so the check never rejects an honest proposal.
#[tokio::test]
async fn no_state_cert_of_a_chain_crossing_epoch_boundaries_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    assert!(
        proposals.iter().any(|p| p.state_cert.is_some()),
        "chain must cross an epoch boundary with a genuine state_cert attached"
    );

    for proposal in &proposals {
        let block = proposal.block_header.block_number;
        assert_eq!(
            proposal.state_cert.is_some(),
            epoch_length(EPOCH_HEIGHT)
                .position(block.saturating_sub(1))
                .is_root(),
            "block {block} carries state_cert={}",
            proposal.state_cert.is_some(),
        );
        assert!(state_cert_matches_parent(proposal, epoch_length(EPOCH_HEIGHT)).is_ok());
    }
}

/// See [`state_cert_matches_parent`] for why this field needs its own check: a
/// relay could attach one without invalidating the leader's signature.
#[tokio::test]
async fn state_cert_on_a_non_epoch_root_proposal_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let proposal = at_block(&proposals, EPOCH_HEIGHT + 5);
    let parent_block = proposal.block_header.block_number - 1;
    assert!(
        !epoch_length(EPOCH_HEIGHT).position(parent_block).is_root(),
        "fixture precondition: parent block must not be an epoch root"
    );
    assert!(
        proposal.state_cert.is_none(),
        "fixture precondition: an ordinary proposal carries no state_cert"
    );

    let genuine = proposals
        .iter()
        .find_map(|p| p.state_cert.clone())
        .expect("fixture precondition: chain carries a genuine state_cert");
    let mut tampered = proposal.clone();
    tampered.state_cert = Some(genuine);

    assert!(
        matches!(
            state_cert_matches_parent(&tampered, epoch_length(EPOCH_HEIGHT)),
            Err(MalformedProposal::StateCertUnexpected(_))
        ),
        "a state_cert attached to a non-epoch-root proposal must be rejected"
    );
}

/// The other half of the rule: an epoch-root-parent proposal that drops its
/// state_cert must be rejected too, not just one that carries a stray one.
#[tokio::test]
async fn state_cert_missing_at_an_epoch_root_proposal_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let proposal = proposals.iter().find(|p| p.state_cert.is_some()).expect(
        "fixture precondition: some view must carry a state_cert; if this fails the test data no \
         longer covers an epoch-root parent and this test proves nothing",
    );

    let mut stripped = proposal.clone();
    stripped.state_cert = None;

    assert!(
        matches!(
            state_cert_matches_parent(&stripped, epoch_length(EPOCH_HEIGHT)),
            Err(MalformedProposal::StateCertMissing(_))
        ),
        "an epoch-root-parent proposal missing its state_cert must be rejected"
    );
}

/// The epoch selects the committee, so a justify QC that names none cannot be
/// checked against one.
#[tokio::test]
async fn justify_qc_without_an_epoch_is_rejected() {
    let mut proposal = epoch_aware_proposal(EPOCH_HEIGHT).await;
    proposal.justify_qc.data.epoch = None;

    assert!(matches!(
        justify_qc_matches_parent(&proposal, epoch_length(EPOCH_HEIGHT)),
        Err(MalformedProposal::JustifyQcWithoutEpoch(_))
    ));
}

/// The boundary Cert2 a first-of-epoch proposal carries, and the epoch its
/// justify QC names.
fn first_of_epoch(proposals: &[Proposal<TestTypes>]) -> (Proposal<TestTypes>, EpochNumber) {
    let proposal = at_block(proposals, EPOCH_HEIGHT + 1);
    let epoch = proposal.justify_qc.data.epoch.expect("an epoch");
    assert_eq!(epoch, EpochNumber::new(1));
    assert!(proposal.next_epoch_justify_qc.is_some());
    (proposal, epoch)
}

fn rejects_next_epoch_justify_qc(
    proposal: &Proposal<TestTypes>,
    justify_qc_epoch: EpochNumber,
) -> MalformedProposal {
    match next_epoch_justify_qc_matches_parent(
        proposal,
        epoch_length(EPOCH_HEIGHT),
        justify_qc_epoch,
    ) {
        Err(err) => err,
        Ok(cert2) => panic!(
            "expected a mismatch, got {:?}",
            cert2.map(|c| c.view_number)
        ),
    }
}

/// Only the first proposal of an epoch carries a boundary Cert2, and every one
/// of a chain that crosses epoch boundaries carries the one for the block below
/// it, so the check never rejects an honest proposal.
#[tokio::test]
async fn no_next_epoch_justify_qc_of_a_chain_crossing_epoch_boundaries_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;

    for proposal in &proposals {
        let justify_qc_epoch = justify_qc_matches_parent(proposal, epoch_length(EPOCH_HEIGHT))
            .expect("an honest justify_qc");
        let cert2 = next_epoch_justify_qc_matches_parent(
            proposal,
            epoch_length(EPOCH_HEIGHT),
            justify_qc_epoch,
        )
        .unwrap_or_else(|err| panic!("block {} carries {err}", proposal.block_header.block_number));
        let follows_a_boundary = (proposal.block_header.block_number - 1) % EPOCH_HEIGHT == 0
            && proposal.block_header.block_number > 1;
        assert_eq!(
            cert2.is_some(),
            follows_a_boundary,
            "block {} carries a boundary Cert2",
            proposal.block_header.block_number,
        );
    }
}

/// The boundary Cert2 and the justify QC certify one leaf, so they name one
/// view, one epoch and one block. None of the three is covered by the leaf
/// commitment the two share.
#[tokio::test]
async fn next_epoch_justify_qc_certifying_another_view_epoch_or_block_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let (proposal, justify_qc_epoch) = first_of_epoch(&proposals);
    let parent_block = proposal.block_header.block_number - 1;

    // A commit earlier than the block is no commit of it.
    let mut wrong_view = proposal.clone();
    let cert2 = wrong_view.next_epoch_justify_qc.as_mut().expect("a cert2");
    cert2.view_number = proposal.justify_qc.view_number() - 1;
    assert!(matches!(
        rejects_next_epoch_justify_qc(&wrong_view, justify_qc_epoch),
        MalformedProposal::NextEpochJustifyQcParent { claimed_view, parent_view, .. }
            if claimed_view + 1 == parent_view
    ));

    // A later one is: a re-vote commits the block again at a view of its own,
    // and the first block of the next epoch still names the block's own QC.
    let mut revoted = proposal.clone();
    revoted.view_number += 1;
    let cert2 = revoted.next_epoch_justify_qc.as_mut().expect("a cert2");
    cert2.view_number += 1;
    assert!(
        next_epoch_justify_qc_matches_parent(
            &revoted,
            epoch_length(EPOCH_HEIGHT),
            justify_qc_epoch
        )
        .is_ok(),
        "a commit at a later view than the block is accepted"
    );

    // But not one at the proposal's own view or later: the first block comes
    // after the commit of its parent.
    let mut too_late = proposal.clone();
    let cert2 = too_late.next_epoch_justify_qc.as_mut().expect("a cert2");
    cert2.view_number = proposal.view_number;
    assert!(matches!(
        rejects_next_epoch_justify_qc(&too_late, justify_qc_epoch),
        MalformedProposal::NextEpochJustifyQcNotEarlier { .. }
    ));

    let mut wrong_epoch = proposal.clone();
    let cert2 = wrong_epoch.next_epoch_justify_qc.as_mut().expect("a cert2");
    cert2.data.epoch = justify_qc_epoch + 1;
    assert!(matches!(
        rejects_next_epoch_justify_qc(&wrong_epoch, justify_qc_epoch),
        MalformedProposal::NextEpochJustifyQcParent { claimed_epoch, .. }
            if claimed_epoch == justify_qc_epoch + 1
    ));

    let mut wrong_block = proposal.clone();
    let cert2 = wrong_block.next_epoch_justify_qc.as_mut().expect("a cert2");
    cert2.data.block_number = parent_block + 1;
    assert!(matches!(
        rejects_next_epoch_justify_qc(&wrong_block, justify_qc_epoch),
        MalformedProposal::NextEpochJustifyQcParent { claimed_block, .. }
            if claimed_block == parent_block + 1
    ));
}

/// A proposal that follows a boundary block must carry the certificate, and it
/// must certify the leaf its justify QC does.
#[tokio::test]
async fn missing_or_unrelated_next_epoch_justify_qc_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let (proposal, justify_qc_epoch) = first_of_epoch(&proposals);

    let mut missing = proposal.clone();
    missing.next_epoch_justify_qc = None;
    assert!(matches!(
        rejects_next_epoch_justify_qc(&missing, justify_qc_epoch),
        MalformedProposal::NextEpochJustifyQcMissing(_)
    ));

    let mut unrelated = proposal.clone();
    let other_leaf = proposal_commitment(&at_block(&proposals, 1));
    unrelated
        .next_epoch_justify_qc
        .as_mut()
        .expect("a cert2")
        .data
        .leaf_commit = other_leaf;
    assert!(matches!(
        rejects_next_epoch_justify_qc(&unrelated, justify_qc_epoch),
        MalformedProposal::NextEpochJustifyQcLeafCommit(_)
    ));
}

/// Every proposal of a chain that crosses epoch boundaries follows the view its
/// justify QC certifies, so the check never rejects an honest proposal. The
/// fixture chains view by view, so none of them carries evidence.
#[tokio::test]
async fn no_view_order_of_a_chain_crossing_epoch_boundaries_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;

    for proposal in &proposals {
        let evidence = view_change_evidence_matches_parent(proposal)
            .unwrap_or_else(|err| panic!("view {} {err}", proposal.view_number));
        assert!(evidence.is_none());
    }
}

/// A proposal extends an earlier view. A justify QC for the proposal's own view
/// or a later one describes no parent to walk to, and evidence for the
/// preceding view does not make it one.
#[tokio::test]
async fn justify_qc_at_or_after_the_proposal_view_is_rejected() {
    let proposals = chain_crossing_epoch_boundaries().await;
    let proposal = at_block(&proposals, EPOCH_HEIGHT + 5);
    let view = proposal.view_number;

    for parent_view in [view, view + 1] {
        let mut tampered = proposal.clone();
        tampered.justify_qc.view_number = parent_view;
        assert!(matches!(
            view_change_evidence_matches_parent(&tampered),
            Err(MalformedProposal::ParentNotEarlier { view: v, parent_view: p })
                if v == view && p == parent_view
        ));
    }
}

/// A proposal that skips views carries a timeout certificate for the view
/// immediately before it, and nothing else will do.
#[tokio::test]
async fn skipping_views_without_evidence_for_the_previous_view_is_rejected() {
    let data = TestData::new_with_epoch_height(21, EPOCH_HEIGHT).await;
    let source = data
        .views
        .iter()
        .find(|v| v.proposal.data.block_header.block_number == EPOCH_HEIGHT + 5)
        .expect("chain reaches the block");
    let evidence_for = |view| match source.timeout_cert.clone() {
        TimeoutEvidence::V2(mut tc) => {
            tc.view_number = view;
            tc.data.view = view;
            TimeoutEvidence::V2(tc)
        },
        TimeoutEvidence::V3(mut tc) => {
            tc.view_number = view;
            TimeoutEvidence::V3(tc)
        },
    };

    let mut skips = source.proposal.data.clone();
    let view = skips.view_number;
    skips.justify_qc.view_number = view - 2;
    assert!(matches!(
        view_change_evidence_matches_parent(&skips),
        Err(MalformedProposal::ViewChangeEvidenceMissing(v)) if v == view
    ));

    let mut wrong_view = skips.clone();
    wrong_view.view_change_evidence = Some(evidence_for(view - 2));
    assert!(matches!(
        view_change_evidence_matches_parent(&wrong_view),
        Err(MalformedProposal::ViewChangeEvidenceView { evidence_view, .. })
            if evidence_view == view - 2
    ));

    let mut correct = skips;
    correct.view_change_evidence = Some(evidence_for(view - 1));
    assert!(view_change_evidence_matches_parent(&correct).is_ok_and(|tc| tc.is_some()));
}

/// A proposal that follows its parent directly may still carry a timeout
/// certificate, and it is checked like one that skips views: it must be for the
/// view before, and its signatures must verify.
///
/// The certificate is part of the block, so an unchecked one would let a faulty
/// leader put a forged certificate into the chain.
#[tokio::test]
async fn evidence_on_a_proposal_that_follows_its_parent_is_checked() {
    let data = TestData::new_with_epoch_height(3, EPOCH_HEIGHT).await;
    let [.., previous, view] = data.views.as_slice() else {
        panic!("three views");
    };
    let with_evidence = |evidence: TimeoutEvidence<TestTypes>| {
        let mut proposal = view.proposal.clone();
        proposal.data.view_change_evidence = Some(evidence);
        let leaf: Leaf2<TestTypes> = proposal.data.clone().into();
        proposal.signature = BLSPubKey::sign(
            &view.leader_private_key,
            leaf.commit().as_ref(),
            SchemeId::Bls,
        )
        .expect("sign the proposal");
        proposal
    };
    // This view's certificate, claiming the view before: the right view, but
    // signatures over another one.
    let relabelled = match view.timeout_cert.clone() {
        TimeoutEvidence::V2(mut tc) => {
            tc.view_number = previous.view_number;
            tc.data.view = previous.view_number;
            TimeoutEvidence::V2(tc)
        },
        TimeoutEvidence::V3(mut tc) => {
            tc.view_number = previous.view_number;
            TimeoutEvidence::V3(tc)
        },
    };

    validate_with_genesis_qc(view.proposal.clone(), None)
        .await
        .expect("the proposal without evidence is valid");
    validate_with_genesis_qc(with_evidence(previous.timeout_cert.clone()), None)
        .await
        .expect("evidence for the view before is valid");

    let result = validate_with_genesis_qc(with_evidence(view.timeout_cert.clone()), None).await;
    assert!(
        matches!(
            result,
            Err(ValidationError::Malformed(
                MalformedProposal::ViewChangeEvidenceView { .. }
            ))
        ),
        "expected ViewChangeEvidenceView, got {result:?}"
    );

    let result = validate_with_genesis_qc(with_evidence(relabelled), None).await;
    assert!(
        matches!(result, Err(ValidationError::InvalidViewChangeEvidence(_))),
        "expected InvalidViewChangeEvidence, got {result:?}"
    );
}

/// A timeout certificate whose lock is of a later epoch than the certificate is
/// rejected before the lock's epoch is looked up: no honest signer holds such a
/// lock, and looking it up would wait on a catchup for an epoch of the
/// leader's choosing.
#[tokio::test]
async fn evidence_with_a_lock_of_a_later_epoch_is_rejected_before_lookup() {
    let data = TestData::new_with_epoch_height(3, EPOCH_HEIGHT).await;
    let [.., previous, view] = data.views.as_slice() else {
        panic!("three views");
    };
    let (public_key, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let (membership, _storage, _client) =
        mock_membership_with_num_nodes(10, EPOCH_HEIGHT, public_key);
    let mut lock = previous.cert1.clone();
    lock.data.epoch = Some(view.epoch_number + 1000);
    let committee = membership
        .membership_for_epoch(view.epoch_number)
        .expect("the proposal's committee");
    let evidence = TimeoutEvidence::V3(build_timeout_cert3_with_lock(
        previous.view_number,
        view.epoch_number,
        Some(lock),
        &committee,
    ));
    let mut proposal = view.proposal.clone();
    proposal.data.view_change_evidence = Some(evidence);
    let leaf: Leaf2<TestTypes> = proposal.data.clone().into();
    proposal.signature = BLSPubKey::sign(
        &view.leader_private_key,
        leaf.commit().as_ref(),
        SchemeId::Bls,
    )
    .expect("sign the proposal");

    let mut validator = ProposalValidator::new(
        membership,
        epoch_length(EPOCH_HEIGHT),
        test_timeout_epoch_lock(),
        None,
    );
    validator.validate(ProposalMessage::unchecked(proposal));
    let result = tokio::time::timeout(Duration::from_secs(10), validator.next())
        .await
        .expect("validation does not wait on the lock's epoch")
        .expect("a validation result")
        .map(|_| ());
    assert!(
        matches!(result, Err(ValidationError::InvalidViewChangeEvidence(_))),
        "expected InvalidViewChangeEvidence, got {result:?}"
    );
}

/// A timeout certificate that binds another epoch than its proposal's, later or
/// earlier, is rejected before its committee is looked up, for the same reason.
#[tokio::test]
async fn evidence_of_another_epoch_than_the_proposal_is_rejected_before_lookup() {
    let data = TestData::new_with_epoch_height(3, EPOCH_HEIGHT).await;
    let [.., previous, view] = data.views.as_slice() else {
        panic!("three views");
    };
    let (public_key, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let (membership, _storage, _client) =
        mock_membership_with_num_nodes(10, EPOCH_HEIGHT, public_key);
    let committee = membership
        .membership_for_epoch(view.epoch_number)
        .expect("the proposal's committee");
    let later = view.epoch_number + 1000;
    let earlier = EpochNumber::new(view.epoch_number.saturating_sub(1));
    for tc_epoch in [later, earlier] {
        let evidence = TimeoutEvidence::V3(build_timeout_cert3_with_lock(
            previous.view_number,
            tc_epoch,
            None,
            &committee,
        ));
        let mut proposal = view.proposal.clone();
        proposal.data.view_change_evidence = Some(evidence);
        let leaf: Leaf2<TestTypes> = proposal.data.clone().into();
        proposal.signature = BLSPubKey::sign(
            &view.leader_private_key,
            leaf.commit().as_ref(),
            SchemeId::Bls,
        )
        .expect("sign the proposal");

        let mut validator = ProposalValidator::new(
            membership.clone(),
            epoch_length(EPOCH_HEIGHT),
            test_timeout_epoch_lock(),
            None,
        );
        validator.validate(ProposalMessage::unchecked(proposal));
        let result = tokio::time::timeout(Duration::from_secs(10), validator.next())
            .await
            .expect("validation does not wait on the certificate's epoch")
            .expect("a validation result")
            .map(|_| ());
        assert!(
            matches!(result, Err(ValidationError::ViewChangeEvidenceEpoch { .. })),
            "certificate of epoch {tc_epoch}: expected ViewChangeEvidenceEpoch, got {result:?}"
        );
    }
}

/// Validate `proposal` with a validator that accepts `genesis_qc` at the genesis
/// view.
async fn validate_with_genesis_qc(
    proposal: SignedProposal<TestTypes, Proposal<TestTypes>>,
    genesis_qc: Option<&Certificate1<TestTypes>>,
) -> Result<(), ValidationError> {
    let (public_key, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let (membership, _storage, _client) =
        mock_membership_with_num_nodes(10, EPOCH_HEIGHT, public_key);
    let mut validator = ProposalValidator::new(
        membership,
        epoch_length(EPOCH_HEIGHT),
        test_upgrade_lock(),
        genesis_qc,
    );
    validator.validate(ProposalMessage::unchecked(proposal));
    validator
        .next()
        .await
        .expect("a validation result")
        .map(|_| ())
}

/// A justify QC at the genesis view must certify the genesis block.
///
/// The genesis QC is unsigned, so a forgery at that view could otherwise claim
/// any height, and with it any epoch for the proposal.
#[tokio::test]
async fn genesis_justify_qc_certifying_a_later_block_is_rejected() {
    let data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let mut proposal = data.views[0].proposal.data.clone();
    assert_eq!(
        proposal.justify_qc.view_number(),
        ViewNumber::genesis(),
        "setup: the first proposal extends the genesis QC"
    );
    assert!(justify_qc_matches_parent(&proposal, epoch_length(EPOCH_HEIGHT)).is_ok());

    proposal.justify_qc.data.block_number = Some(23);
    proposal.justify_qc.data.epoch = Some(EpochNumber::new(3));
    proposal.block_header.block_number = 24;
    proposal.epoch = EpochNumber::new(3);
    assert!(matches!(
        justify_qc_matches_parent(&proposal, epoch_length(EPOCH_HEIGHT)),
        Err(MalformedProposal::GenesisJustifyQcBlockNumber { claimed: 23, .. })
    ));
}

/// A justify QC at the genesis view must be the genesis QC itself.
///
/// The genuine first proposal passes against its own parent and fails against
/// any other certificate claiming that view, or when the validator knows no
/// genesis QC at all.
#[tokio::test]
async fn genesis_justify_qc_must_be_the_genesis_qc() {
    let data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let proposal = data.views[0].proposal.clone();
    let genesis_qc = proposal.data.justify_qc.clone();

    validate_with_genesis_qc(proposal.clone(), Some(&genesis_qc))
        .await
        .expect("the genuine first proposal is valid");

    let mut other = genesis_qc.clone();
    other.data.leaf_commit = Commitment::default_commitment_no_preimage();
    for known in [Some(&other), None] {
        let result = validate_with_genesis_qc(proposal.clone(), known).await;
        assert!(
            matches!(result, Err(ValidationError::NotGenesisQc(v)) if v == ViewNumber::new(1)),
            "expected NotGenesisQc, got {result:?}"
        );
    }
}

/// An upgrade certificate at the genesis view is signature-checked like any
/// other.
///
/// `is_valid_cert` passes every certificate at the genesis view, and the
/// expected upgrade data exists for any view, so an unsigned one would let a
/// leader decide an upgrade that no quorum voted for.
#[tokio::test]
async fn unsigned_genesis_upgrade_certificate_is_rejected() {
    let data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let view = &data.views[0];
    let mut proposal = view.proposal.clone();
    let genesis_qc = proposal.data.justify_qc.clone();

    let upgrade_data = expected_upgrade_data(
        &test_upgrade_lock::<TestTypes>().upgrade(),
        ViewNumber::genesis(),
        proposal.data.epoch,
    )
    .expect("upgrade data for the genesis view");
    proposal.data.upgrade_certificate = Some(UpgradeCertificate2::new(
        upgrade_data.clone(),
        upgrade_data.commit(),
        ViewNumber::genesis(),
        None,
        PhantomData,
    ));
    let leaf: Leaf2<TestTypes> = proposal.data.clone().into();
    proposal.signature = BLSPubKey::sign(
        &view.leader_private_key,
        leaf.commit().as_ref(),
        SchemeId::Bls,
    )
    .expect("sign the proposal");

    let result = validate_with_genesis_qc(proposal, Some(&genesis_qc)).await;
    assert!(
        matches!(result, Err(ValidationError::InvalidUpgradeCertificate(_))),
        "expected InvalidUpgradeCertificate, got {result:?}"
    );
}
