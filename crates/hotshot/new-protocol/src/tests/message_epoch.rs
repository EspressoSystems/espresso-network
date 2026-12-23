//! The epoch a message names, through `HasEpoch` on `ConsensusMessage` and on
//! `MessageType`.
//!
//! Each message names the epoch stored in its payload. The payloads are
//! relabelled with epochs of their own, different from their view and from
//! every other epoch they carry (the epoch of a certificate inside them, the
//! target epoch of a VID share), so the test fails if a message reads the
//! wrong one.

use std::marker::PhantomData;

use committable::Committable;
use hotshot_example_types::{block_types::TestTransaction, node_types::TestTypes};
use hotshot_types::{
    consensus_signature::ConsensusPrivKey,
    data::{EpochNumber, UpgradeProposal2, ViewNumber},
    message::Proposal as SignedProposal,
    request_response::ProposalRequestPayload,
    signature_key::BLSPubKey,
    simple_certificate::TimeoutCertificate2,
    simple_vote::{HasEpoch, TimeoutData2},
    traits::signature_key::{SchemeId, SignatureKey},
};

use super::common::{
    signing::test_signer,
    utils::{TestData, TestView, build_timeout_cert3_with_lock, mock_membership},
};
use crate::{
    helpers::test_upgrade_lock,
    message::{
        BlockMessage, CatchupEvidence, Certificate1, ConsensusMessage, DedupManifest,
        EpochChangeMessage, Message, MessageType, ProposalFetchMessage, ProposalFetchRequest,
        ReVote, ReVoteMessage, TransactionMessage, Validated,
        certificate::{CertificateFetchMessage, CertificateId, FetchedCertificate},
        fetch::{Request, Response},
        payload::{PayloadFetchMessage, PayloadRequestBody, PayloadResponseBody},
    },
    upgrade::expected_upgrade_data,
};

type Consensus = ConsensusMessage<TestTypes, Validated>;
type Kind = MessageType<TestTypes, Validated>;

/// The view of the messages the tests build themselves. It is no epoch any
/// test expects.
const VIEW: ViewNumber = ViewNumber::new(7);

fn epoch(n: u64) -> EpochNumber {
    EpochNumber::new(n)
}

/// The key pair of the test node with index `i`.
fn key_pair(i: u64) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], i)
}

/// View 1 of epoch 1 of the test data, whose payloads the tests relabel.
async fn test_view() -> TestView {
    TestData::new(1).await.views.swap_remove(0)
}

/// The consensus message `message` carries.
fn consensus(message: Message<TestTypes, Validated>) -> Consensus {
    match message.message_type {
        MessageType::Consensus(message) => message,
        other => panic!("not a consensus message: {other:?}"),
    }
}

/// `view`'s Certificate1, relabelled with `epoch`.
fn cert1_of(view: &TestView, epoch: Option<EpochNumber>) -> Certificate1<TestTypes> {
    let mut cert = view.cert1.clone();
    cert.data.epoch = epoch;
    cert
}

/// `view`'s proposal, signed by its leader, relabelled with `epoch` and
/// justified by a certificate of epoch 2.
fn proposal_of(
    view: &TestView,
    epoch: EpochNumber,
) -> SignedProposal<TestTypes, crate::message::Proposal<TestTypes>> {
    let mut proposal = view.proposal.clone();
    proposal.data.epoch = epoch;
    proposal.data.justify_qc.data.epoch = Some(self::epoch(2));
    proposal
}

// `ConsensusMessage`

/// A proposal names the epoch of its proposal, not that of its justifying
/// certificate.
#[tokio::test]
async fn proposal_names_the_epoch_of_its_proposal() {
    let view = test_view().await;
    let mut message = view.proposal_message();
    message.proposal = proposal_of(&view, epoch(3));

    assert_eq!(Consensus::Proposal(message).epoch(), Some(epoch(3)));
}

/// A vote1 names the epoch of its vote, and none for a vote from before
/// epochs.
#[tokio::test]
async fn vote1_names_the_epoch_of_its_vote() {
    let view = test_view().await;
    let Consensus::Vote1(mut vote1) = consensus(view.vote1_input(2)) else {
        panic!("setup: a vote1");
    };

    vote1.vote.data.epoch = Some(epoch(3));
    assert_eq!(Consensus::Vote1(vote1.clone()).epoch(), Some(epoch(3)));

    vote1.vote.data.epoch = None;
    assert_eq!(Consensus::Vote1(vote1).epoch(), None);
}

/// A vote2 names the epoch of its vote.
#[tokio::test]
async fn vote2_names_the_epoch_of_its_vote() {
    let view = test_view().await;
    let Consensus::Vote2(mut vote2) = consensus(view.vote2_input(2)) else {
        panic!("setup: a vote2");
    };
    vote2.data.epoch = epoch(4);

    assert_eq!(Consensus::Vote2(vote2).epoch(), Some(epoch(4)));
}

/// A Certificate1 and a high QC name the epoch of their certificate, and none
/// for a certificate from before epochs.
#[tokio::test]
async fn certificate1_and_high_qc_name_the_epoch_of_their_certificate() {
    let view = test_view().await;
    let key = key_pair(2).0;

    let cert = cert1_of(&view, Some(epoch(3)));
    assert_eq!(
        Consensus::Certificate1(cert.clone(), key).epoch(),
        Some(epoch(3))
    );
    assert_eq!(Consensus::HighQc(cert).epoch(), Some(epoch(3)));

    let cert = cert1_of(&view, None);
    assert_eq!(Consensus::Certificate1(cert.clone(), key).epoch(), None);
    assert_eq!(Consensus::HighQc(cert).epoch(), None);
}

/// A Certificate2 names the epoch of its certificate.
#[tokio::test]
async fn certificate2_names_the_epoch_of_its_certificate() {
    let view = test_view().await;
    let mut cert = view.cert2.clone();
    cert.data.epoch = epoch(4);

    assert_eq!(
        Consensus::Certificate2(cert, key_pair(2).0).epoch(),
        Some(epoch(4))
    );
}

/// A timeout vote names the epoch of its vote, not that of its catchup
/// evidence, and none for a vote from before epochs.
#[tokio::test]
async fn timeout_vote_names_the_epoch_of_its_vote() {
    let view = test_view().await;
    let evidence = CatchupEvidence::Qc(cert1_of(&view, Some(epoch(2))));
    let Consensus::TimeoutVote(mut message) =
        consensus(view.timeout_vote2_input_for_epoch(2, epoch(3), Some(evidence)))
    else {
        panic!("setup: a timeout vote");
    };
    assert_eq!(message.vote.data.epoch, Some(epoch(3)), "setup");

    assert_eq!(
        Consensus::TimeoutVote(message.clone()).epoch(),
        Some(epoch(3))
    );

    message.vote.data.epoch = None;
    assert_eq!(Consensus::TimeoutVote(message).epoch(), None);
}

/// A lock-carrying timeout vote names its own epoch, not that of its lock.
#[tokio::test]
async fn timeout_vote3_names_its_epoch() {
    let view = test_view().await;
    let Consensus::TimeoutVote3(mut message) =
        consensus(view.timeout_vote3_input_for_epoch(2, epoch(3), None))
    else {
        panic!("setup: a lock-carrying timeout vote");
    };
    message.view = VIEW;
    message.lock = Some(cert1_of(&view, Some(epoch(2))));

    assert_eq!(Consensus::TimeoutVote3(message).epoch(), Some(epoch(3)));
}

/// A timeout certificate names the epoch of its certificate, and none for a
/// certificate from before epochs.
#[tokio::test]
async fn timeout_certificate_names_the_epoch_of_its_certificate() {
    let certificate = |epoch| {
        let data = TimeoutData2 { view: VIEW, epoch };
        let commit = data.commit();
        TimeoutCertificate2::<TestTypes>::new(data, commit, VIEW, None, PhantomData)
    };

    assert_eq!(
        Consensus::TimeoutCertificate(certificate(Some(epoch(3)))).epoch(),
        Some(epoch(3))
    );
    assert_eq!(
        Consensus::TimeoutCertificate(certificate(None)).epoch(),
        None
    );
}

/// A lock-carrying timeout certificate names its own epoch, not that of its
/// lock.
#[tokio::test]
async fn timeout_certificate3_names_its_epoch() {
    let view = test_view().await;
    let membership = mock_membership()
        .membership_for_epoch(EpochNumber::genesis())
        .expect("the genesis epoch resolves");
    let mut certificate =
        build_timeout_cert3_with_lock(VIEW, EpochNumber::genesis(), None, &membership);
    certificate.epoch = epoch(4);
    certificate.latest.lock_cert = Some(cert1_of(&view, Some(epoch(2))));

    assert_eq!(
        Consensus::TimeoutCertificate3(certificate).epoch(),
        Some(epoch(4))
    );
}

/// An epoch change names the epoch its own `HasEpoch` names: that of its
/// Certificate1, not those of its Certificate2 or its proposal.
#[tokio::test]
async fn epoch_change_names_its_own_epoch() {
    let view = test_view().await;
    let mut cert2 = view.cert2.clone();
    cert2.data.epoch = epoch(4);
    let change = EpochChangeMessage::validated(
        cert1_of(&view, Some(epoch(3))),
        cert2,
        proposal_of(&view, epoch(5)).data,
    );
    assert_eq!(change.epoch(), Some(epoch(3)), "setup");

    assert_eq!(
        Consensus::EpochChange(change.clone()).epoch(),
        change.epoch()
    );
}

/// A re-vote request names the epoch its own `HasEpoch` names: the epoch it
/// votes in, not that of its certificate.
#[tokio::test]
async fn revote_names_its_own_epoch() {
    let view = test_view().await;
    let (_, private_key) = key_pair(2);
    let revote = ReVote {
        view: VIEW,
        epoch: epoch(6),
        cert1: cert1_of(&view, Some(epoch(2))),
        timeout: None,
    };
    let message = ReVoteMessage::new(revote, &test_signer(&private_key)).expect("the leader signs");
    assert_eq!(message.epoch(), Some(epoch(6)), "setup");

    assert_eq!(Consensus::ReVote(message.clone()).epoch(), message.epoch());
}

/// A VID share fragment names its own epoch, not the epoch of its recipient,
/// and none when it has no epoch of its own.
#[tokio::test]
async fn vid_share_fragment_names_its_epoch_not_its_target_epoch() {
    let view = test_view().await;
    let fragment = view
        .vid_share_inputs(&key_pair(2).0)
        .into_iter()
        .next()
        .expect("setup: a fragment");
    let Consensus::VidShareFragment(mut fragment) = consensus(fragment) else {
        panic!("setup: a VID share fragment");
    };
    fragment.data.target_epoch = Some(epoch(4));

    fragment.data.epoch = Some(epoch(3));
    assert_eq!(
        Consensus::VidShareFragment(fragment.clone()).epoch(),
        Some(epoch(3))
    );

    fragment.data.epoch = None;
    assert_eq!(Consensus::VidShareFragment(fragment).epoch(), None);
}

/// A VID share broadcast names the share's own epoch, not the epoch of its
/// recipient, and none when it has no epoch of its own.
#[tokio::test]
async fn vid_share_broadcast_names_its_epoch_not_its_target_epoch() {
    let view = test_view().await;
    let mut share = view.vid_share_for(&key_pair(2).0);
    share.target_epoch = Some(epoch(4));

    share.epoch = Some(epoch(3));
    assert_eq!(
        Consensus::VidShareBroadcast(share.clone()).epoch(),
        Some(epoch(3))
    );

    share.epoch = None;
    assert_eq!(Consensus::VidShareBroadcast(share).epoch(), None);
}

/// An upgrade proposal and an upgrade vote name the epoch of their upgrade
/// data.
#[tokio::test]
async fn upgrade_proposal_and_vote_name_the_epoch_of_their_data() {
    let view = test_view().await;
    let (_, private_key) = key_pair(2);
    let upgrade = test_upgrade_lock::<TestTypes>().upgrade();
    let data = expected_upgrade_data(&upgrade, VIEW, epoch(3)).expect("the view is small");
    let signature = BLSPubKey::sign(&private_key, data.commit().as_ref(), SchemeId::Bls)
        .expect("the key signs");
    let proposal = SignedProposal::new(
        UpgradeProposal2 {
            upgrade_proposal: data,
            view_number: VIEW,
        },
        signature,
    );

    assert_eq!(Consensus::UpgradeProposal(proposal).epoch(), Some(epoch(3)));
    assert_eq!(
        consensus(view.upgrade_vote_input_for_epoch(2, epoch(5))).epoch(),
        Some(epoch(5))
    );
}

// `MessageType`

/// A consensus message type names the epoch of the consensus message it
/// carries, also none.
#[tokio::test]
async fn consensus_message_type_names_the_epoch_of_its_message() {
    let view = test_view().await;
    let mut proposal = view.proposal_message();
    proposal.proposal = proposal_of(&view, epoch(3));
    let mut cert2 = view.cert2.clone();
    cert2.data.epoch = epoch(4);
    let Consensus::Vote1(mut vote1) = consensus(view.vote1_input(2)) else {
        panic!("setup: a vote1");
    };
    vote1.vote.data.epoch = None;

    assert_eq!(
        Kind::Consensus(Consensus::Proposal(proposal)).epoch(),
        Some(epoch(3))
    );
    assert_eq!(
        Kind::Consensus(Consensus::Certificate2(cert2, key_pair(2).0)).epoch(),
        Some(epoch(4))
    );
    assert_eq!(Kind::Consensus(Consensus::Vote1(vote1)).epoch(), None);
}

/// Of the block messages, a dedup manifest names its epoch, and a message of
/// transactions names none.
#[test]
fn block_messages_name_the_epoch_of_a_dedup_manifest_only() {
    let manifest = DedupManifest {
        view: VIEW,
        epoch: epoch(3),
        hashes: vec![TestTransaction::new(vec![1]).commit()],
    };
    let transactions = TransactionMessage {
        view: VIEW,
        transactions: vec![TestTransaction::new(vec![1])],
    };

    assert_eq!(
        Kind::Block(BlockMessage::DedupManifest(manifest)).epoch(),
        Some(epoch(3))
    );
    assert_eq!(
        Kind::Block(BlockMessage::Transactions(transactions)).epoch(),
        None
    );
}

/// Of the proposal fetch messages, a response names the epoch of the proposal
/// it carries, and a request names none.
#[tokio::test]
async fn proposal_fetch_names_the_epoch_of_a_response_only() {
    let view = test_view().await;
    let (key, private_key) = key_pair(2);
    let payload = ProposalRequestPayload {
        view_number: VIEW,
        key,
    };
    let signature = BLSPubKey::sign(&private_key, payload.commit().as_ref(), SchemeId::Bls)
        .expect("the key signs");
    let request = ProposalFetchRequest { payload, signature };

    assert_eq!(
        Kind::ProposalFetch(ProposalFetchMessage::Response(Box::new(proposal_of(
            &view,
            epoch(4)
        ))))
        .epoch(),
        Some(epoch(4))
    );
    assert_eq!(
        Kind::ProposalFetch(ProposalFetchMessage::Request(request)).epoch(),
        None
    );
}

/// A certificate hint, its request and its response all name the epoch of the
/// certificate, so each goes out under the node's key in that epoch.
#[tokio::test]
async fn certificate_fetch_names_the_epoch_of_its_certificate() {
    let mut cert2 = test_view().await.cert2;
    cert2.data.epoch = epoch(5);
    let id = CertificateId::of_certificate2(&cert2);
    let response = CertificateFetchMessage::Response(FetchedCertificate::Certificate2(cert2));

    for message in [
        CertificateFetchMessage::Hint(id),
        CertificateFetchMessage::Request(id),
        response,
    ] {
        assert_eq!(Kind::CertificateFetch(message).epoch(), Some(epoch(5)));
    }
}

/// External messages and payload fetch messages name no epoch.
#[test]
fn external_and_payload_fetch_messages_name_no_epoch() {
    let payload_request = PayloadFetchMessage::Req(Request::new(VIEW, PayloadRequestBody));
    let payload_response =
        PayloadFetchMessage::Res(Response::new(VIEW, PayloadResponseBody::NotAvailable));

    assert_eq!(Kind::External(vec![3, 7]).epoch(), None);
    assert_eq!(Kind::PayloadFetch(payload_request).epoch(), None);
    assert_eq!(Kind::PayloadFetch(payload_response).epoch(), None);
}
