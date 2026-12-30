//! A node refuses a message with a certificate in digest form, wherever the message holds it.
//!
//! The digest form holds no signatures, so no check can pass it. But some certificates of a
//! message are never checked: those in the proposal of an epoch change, the certificate of a stale
//! lock, and any certificate at the genesis view. So the network refuses the message before
//! anything reads it.

use std::{marker::PhantomData, net::Ipv4Addr, time::Duration};

use committable::Committable;
use hotshot_example_types::node_types::TestTypes;
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    PeerConnectInfo,
    addr::NetAddr,
    consensus_signature::ConsensusQc,
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    simple_certificate::{
        TimeoutCertificate2, TimeoutCertificate3, TimeoutEvidence, TimeoutSignatures,
        UpgradeCertificate2,
    },
    simple_vote::{SimpleVote, TimeoutData2},
    traits::signature_key::SignatureKey,
    x25519::Keypair,
};
use tokio::time::timeout;

use super::common::{
    certs::slh_dsa_certificate_forms,
    signing::test_signer,
    utils::{TestData, TestView, build_timeout_cert3_with_lock, mock_membership},
};
use crate::{
    helpers::{test_timeout_epoch_lock, test_upgrade_lock},
    message::{
        CatchupEvidence, Certificate1, Certificate2, ConsensusMessage, EpochChangeMessage, Message,
        MessageType, Proposal, ProposalFetchMessage, ReVote, ReVoteMessage, TimeoutBallot,
        TimeoutVoteMessage, TimeoutVoteMessage3, Validated,
        certificate::{CertificateFetchMessage, EpochRootCertificate1, FetchedCertificate},
    },
    network::{Cliquenet, NetworkError},
    upgrade::expected_upgrade_data,
};

type Messages = Vec<(String, MessageType<TestTypes, Validated>)>;

/// Views of the test chain; the last has a timeout certificate.
const NUM_VIEWS: usize = 5;
/// How long a test waits for a message to arrive.
const ARRIVAL: Duration = Duration::from_secs(10);

/// Each message is received with an SLH-DSA certificate in the same place, so what refuses it is
/// the digest form.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_with_a_certificate_in_digest_form_is_refused() {
    let parts = Parts::new().await;
    let (full, digest) = slh_dsa_certificate_forms();
    let mut peers = Peers::connect().await;

    for (place, message) in parts.messages(&full) {
        let received = peers.deliver(message).await;
        assert!(received.is_ok(), "{place}: {received:?}");
    }
    for (place, message) in parts.messages(&digest) {
        let received = peers.deliver(message).await;
        assert!(
            matches!(received, Err(NetworkError::DigestForm { src }) if src == peers.source_key),
            "{place}: {received:?}"
        );
    }
}

/// A refused message is the peer's fault, so it must not stop the node.
#[test]
fn a_refused_message_is_not_a_critical_error() {
    let src = Keypair::generate().unwrap().public_key();
    assert!(!NetworkError::DigestForm { src }.is_critical());
}

/// Valid parts of messages, for a test to put one certificate into.
struct Parts {
    view: TestView,
    epoch_root: TestView,
    timeout: TimeoutCertificate3<TestTypes>,
}

impl Parts {
    async fn new() -> Self {
        let view = TestData::new(NUM_VIEWS).await.views.pop().unwrap();
        let membership = mock_membership()
            .membership_for_epoch(view.epoch_number)
            .unwrap();
        let mut timeout = build_timeout_cert3_with_lock(
            view.view_number,
            view.epoch_number,
            Some(view.cert1.clone()),
            &membership,
        );
        timeout.earlier.push(TimeoutSignatures {
            lock: None,
            signatures: timeout.latest.signatures.clone(),
        });
        Self {
            view,
            epoch_root: TestData::epoch_root().await,
            timeout,
        }
    }

    /// Every message that holds a certificate, once for each place in it that holds one, with
    /// `qc` in that place alone.
    fn messages(&self, qc: &ConsensusQc) -> Messages {
        let mut messages = self.certificate_messages(qc);
        messages.extend(self.timeout_messages(qc));
        messages.extend(self.fetch_messages(qc));
        for (place, proposal) in self.proposals(qc) {
            let mut signed = self.view.proposal_message();
            signed.proposal.data = proposal.clone();
            let response = ProposalFetchMessage::Response(Box::new(signed.proposal.clone()));
            let epoch_change = EpochChangeMessage::validated(
                self.view.cert1.clone(),
                self.view.cert2.clone(),
                proposal,
            );
            messages.extend([
                (
                    format!("proposal: {place}"),
                    ConsensusMessage::Proposal(signed).into(),
                ),
                (
                    format!("epoch change proposal: {place}"),
                    ConsensusMessage::EpochChange(epoch_change).into(),
                ),
                (
                    format!("fetched proposal: {place}"),
                    MessageType::ProposalFetch(response),
                ),
            ]);
        }
        messages
    }

    /// The messages that hold a `Certificate1` or a `Certificate2`.
    fn certificate_messages(&self, qc: &ConsensusQc) -> Messages {
        let sender = key(SOURCE);
        let proposal = self.view.proposal.data.clone();
        let mut genesis = self.cert1(qc);
        genesis.view_number = ViewNumber::genesis();
        named([
            (
                "certificate1",
                ConsensusMessage::Certificate1(self.cert1(qc), sender),
            ),
            (
                "certificate1 at the genesis view",
                ConsensusMessage::Certificate1(genesis.clone(), sender),
            ),
            (
                "certificate2",
                ConsensusMessage::Certificate2(self.cert2(qc), sender),
            ),
            ("high QC", ConsensusMessage::HighQc(self.cert1(qc))),
            (
                "high QC at the genesis view",
                ConsensusMessage::HighQc(genesis),
            ),
            (
                "epoch change: certificate1",
                ConsensusMessage::EpochChange(EpochChangeMessage::validated(
                    self.cert1(qc),
                    self.view.cert2.clone(),
                    proposal.clone(),
                )),
            ),
            (
                "epoch change: certificate2",
                ConsensusMessage::EpochChange(EpochChangeMessage::validated(
                    self.view.cert1.clone(),
                    self.cert2(qc),
                    proposal,
                )),
            ),
            (
                "re-vote: certificate1",
                ConsensusMessage::ReVote(self.revote(self.cert1(qc), None)),
            ),
        ])
    }

    /// The messages that hold a timeout certificate or a lock.
    fn timeout_messages(&self, qc: &ConsensusQc) -> Messages {
        let mut messages = named([
            (
                "timeout certificate",
                ConsensusMessage::TimeoutCertificate(self.timeout2(qc)),
            ),
            (
                "timeout vote: QC",
                self.timeout_vote(CatchupEvidence::Qc(self.cert1(qc))),
            ),
            (
                "timeout vote: timeout certificate",
                self.timeout_vote(CatchupEvidence::Tc(self.timeout2(qc))),
            ),
            (
                "timeout vote 3: lock",
                self.timeout_vote3(Some(self.cert1(qc)), None),
            ),
            (
                "timeout vote 3: QC",
                self.timeout_vote3(None, Some(CatchupEvidence::Qc(self.cert1(qc)))),
            ),
        ]);
        for (place, timeout) in self.timeouts3(qc) {
            let evidence = CatchupEvidence::Tc3(timeout.clone());
            let revote = self.revote(self.view.cert1.clone(), Some(timeout.clone()));
            messages.extend(
                [
                    (
                        "timeout certificate 3",
                        ConsensusMessage::TimeoutCertificate3(timeout),
                    ),
                    ("timeout vote", self.timeout_vote(evidence.clone())),
                    ("timeout vote 3", self.timeout_vote3(None, Some(evidence))),
                    ("re-vote", ConsensusMessage::ReVote(revote)),
                ]
                .map(|(message, value)| (format!("{message}: {place}"), value.into())),
            );
        }
        messages
    }

    /// The answers to a request for a certificate.
    fn fetch_messages(&self, qc: &ConsensusQc) -> Messages {
        let root = EpochRootCertificate1 {
            cert1: self.cert1(qc),
            state_cert: self.epoch_root.state_cert.clone().unwrap(),
        };
        [
            FetchedCertificate::Certificate1(self.cert1(qc)),
            FetchedCertificate::Certificate2(self.cert2(qc)),
            FetchedCertificate::EpochRootCertificate1(Box::new(root)),
        ]
        .map(|certificate| {
            (
                format!("fetched certificate: {:?}", certificate.id()),
                MessageType::CertificateFetch(CertificateFetchMessage::Response(certificate)),
            )
        })
        .into()
    }

    /// The proposal with `qc` in each of the places that hold a certificate.
    fn proposals(&self, qc: &ConsensusQc) -> Vec<(String, Proposal<TestTypes>)> {
        let proposal = &self.view.proposal.data;
        let mut justify_qc = proposal.clone();
        justify_qc.justify_qc.signatures = Some(qc.clone());
        let mut genesis = justify_qc.clone();
        genesis.justify_qc.view_number = ViewNumber::genesis();
        let mut next_epoch_justify_qc = proposal.clone();
        next_epoch_justify_qc.next_epoch_justify_qc = Some(self.cert2(qc));
        let mut upgrade_certificate = proposal.clone();
        upgrade_certificate.upgrade_certificate = Some(self.upgrade_certificate(qc));

        let mut proposals = vec![
            ("justify_qc".to_string(), justify_qc),
            ("justify_qc at the genesis view".to_string(), genesis),
            ("next_epoch_justify_qc".to_string(), next_epoch_justify_qc),
            ("upgrade_certificate".to_string(), upgrade_certificate),
        ];
        let timeout2 = (
            "timeout certificate".to_string(),
            TimeoutEvidence::V2(self.timeout2(qc)),
        );
        let timeouts3 = self
            .timeouts3(qc)
            .map(|(place, timeout)| (place.to_string(), TimeoutEvidence::V3(timeout)));
        for (place, evidence) in [timeout2].into_iter().chain(timeouts3) {
            let mut with_evidence = proposal.clone();
            with_evidence.view_change_evidence = Some(evidence);
            proposals.push((format!("view_change_evidence: {place}"), with_evidence));
        }
        proposals
    }

    /// The lock-carrying timeout certificate with `qc` in each of its places.
    fn timeouts3(&self, qc: &ConsensusQc) -> [(&'static str, TimeoutCertificate3<TestTypes>); 4] {
        let mut latest = self.timeout.clone();
        latest.latest.signatures = qc.clone();
        let mut earlier = self.timeout.clone();
        earlier.earlier[0].signatures = qc.clone();
        let mut lock = self.timeout.clone();
        lock.latest.lock_cert = Some(self.cert1(qc));
        // A lock of an epoch before the previous one is not checked.
        let mut stale_lock = lock.clone();
        stale_lock.epoch = EpochNumber::new(*self.timeout.epoch + 10);
        [
            ("latest signatures", latest),
            ("earlier signatures", earlier),
            ("lock certificate", lock),
            ("stale lock certificate", stale_lock),
        ]
    }

    fn cert1(&self, qc: &ConsensusQc) -> Certificate1<TestTypes> {
        let mut certificate = self.view.cert1.clone();
        certificate.signatures = Some(qc.clone());
        certificate
    }

    fn cert2(&self, qc: &ConsensusQc) -> Certificate2<TestTypes> {
        let mut certificate = self.view.cert2.clone();
        certificate.signatures = Some(qc.clone());
        certificate
    }

    fn timeout2(&self, qc: &ConsensusQc) -> TimeoutCertificate2<TestTypes> {
        let view = self.view.view_number;
        let data = self.timeout_data2();
        TimeoutCertificate2::new(
            data.clone(),
            data.commit(),
            view,
            Some(qc.clone()),
            PhantomData,
        )
    }

    fn upgrade_certificate(&self, qc: &ConsensusQc) -> UpgradeCertificate2<TestTypes> {
        let view = self.view.view_number;
        let upgrade = test_upgrade_lock::<TestTypes>().upgrade();
        let data = expected_upgrade_data(&upgrade, view, self.view.epoch_number).unwrap();
        UpgradeCertificate2::new(
            data.clone(),
            data.commit(),
            view,
            Some(qc.clone()),
            PhantomData,
        )
    }

    fn timeout_data2(&self) -> TimeoutData2 {
        TimeoutData2 {
            view: self.view.view_number,
            epoch: Some(self.view.epoch_number),
        }
    }

    fn timeout_vote(
        &self,
        evidence: CatchupEvidence<TestTypes>,
    ) -> ConsensusMessage<TestTypes, Validated> {
        let vote = SimpleVote::create_signed_vote(
            self.timeout_data2(),
            self.view.view_number,
            &test_signer(&private_key(SOURCE)),
            &test_upgrade_lock(),
        )
        .unwrap();
        ConsensusMessage::TimeoutVote(TimeoutVoteMessage {
            vote,
            evidence: Some(evidence),
        })
    }

    fn timeout_vote3(
        &self,
        lock: Option<Certificate1<TestTypes>>,
        evidence: Option<CatchupEvidence<TestTypes>>,
    ) -> ConsensusMessage<TestTypes, Validated> {
        let ballot = TimeoutBallot::sign(
            self.view.view_number,
            self.view.epoch_number,
            lock,
            &test_signer(&private_key(SOURCE)),
            &test_timeout_epoch_lock(),
        )
        .unwrap();
        ConsensusMessage::TimeoutVote3(TimeoutVoteMessage3::new(ballot, evidence))
    }

    fn revote(
        &self,
        cert1: Certificate1<TestTypes>,
        timeout: Option<TimeoutCertificate3<TestTypes>>,
    ) -> ReVoteMessage<TestTypes, Validated> {
        let revote = ReVote {
            view: self.view.view_number + 1,
            epoch: self.view.epoch_number,
            cert1,
            timeout,
        };
        ReVoteMessage::new(revote, &test_signer(&private_key(SOURCE))).unwrap()
    }
}

/// Test key index of the node that sends, and of the one that receives.
const SOURCE: u64 = 1;
const RECEIVER: u64 = 0;

/// Two connected nodes.
struct Peers {
    source: Cliquenet<TestTypes>,
    source_key: hotshot_types::x25519::PublicKey,
    receiver: Cliquenet<TestTypes>,
}

impl Peers {
    async fn connect() -> Self {
        let [(source, source_info), (receiver, receiver_info)] = [identity(), identity()];
        Self {
            source_key: source_info.x25519_key,
            source: network(
                SOURCE,
                source,
                &source_info,
                (key(RECEIVER), &receiver_info),
            )
            .await,
            receiver: network(
                RECEIVER,
                receiver,
                &receiver_info,
                (key(SOURCE), &source_info),
            )
            .await,
        }
    }

    /// Sends `message` and returns what the receiver makes of the next message that arrives.
    async fn deliver(
        &mut self,
        message_type: MessageType<TestTypes, Validated>,
    ) -> Result<(), NetworkError> {
        let message = Message {
            sender: key(SOURCE),
            message_type,
        };
        self.source
            .sender()
            .unicast(ViewNumber::new(1), &key(RECEIVER), &message)
            .unwrap();
        timeout(ARRIVAL, self.receiver.receive())
            .await
            .expect("the message arrives")
            .map(|_| ())
    }
}

fn named<const N: usize>(
    messages: [(&str, ConsensusMessage<TestTypes, Validated>); N],
) -> Messages {
    messages
        .map(|(place, message)| (place.to_string(), message.into()))
        .into()
}

async fn network(
    node: u64,
    keypair: Keypair,
    info: &PeerConnectInfo,
    (peer, peer_info): (BLSPubKey, &PeerConnectInfo),
) -> Cliquenet<TestTypes> {
    Cliquenet::create(
        "test-digest-form",
        key(node),
        keypair,
        info.p2p_addr.clone(),
        [(peer, peer_info.clone())],
        None,
        test_upgrade_lock(),
        Box::new(NoMetrics),
    )
    .await
    .unwrap()
}

fn identity() -> (Keypair, PeerConnectInfo) {
    let keypair = Keypair::generate().unwrap();
    let port = test_utils::reserve_tcp_port().unwrap();
    let info = PeerConnectInfo {
        x25519_key: keypair.public_key(),
        p2p_addr: NetAddr::Inet(Ipv4Addr::LOCALHOST.into(), port),
    };
    (keypair, info)
}

fn key(node: u64) -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], node).0
}

fn private_key(node: u64) -> <BLSPubKey as SignatureKey>::PrivateKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], node).1
}
