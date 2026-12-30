//! Networks of dual-key nodes that switch from BLS keys to SLH-DSA keys at an
//! epoch.
//!
//! Every check uses one rule: a certificate or signature is of the scheme of
//! the epoch it names (the `epoch()` of the certificate, vote or proposal), BLS
//! before [`SWITCH_EPOCH`] and SLH-DSA from it on. That is not always the
//! epoch of the block it certifies: the first proposal of an epoch carries the
//! certificates of the last block of the epoch before.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use hotshot_example_types::{node_types::TestTypesDualKey, storage_types::TestStorage};
use hotshot_types::{
    addr::NetAddr,
    consensus_signature::{ConsensusQc, ConsensusSignature},
    data::{EpochNumber, QuorumProposalWrapper, ViewChangeEvidence2, ViewNumber},
    message::Proposal as SignedProposal,
    new_protocol::Proposal as WireProposal,
    simple_certificate::{SimpleCertificate, Threshold, TimeoutCertificate3, TimeoutEvidence},
    simple_vote::{HasEpoch, SimpleVote, Voteable},
    traits::signature_key::{SchemeId, SignatureKey},
};

use crate::{
    message::{CatchupEvidence, ConsensusMessage, MessageType, ReVoteMessage, TimeoutVoteMessage3},
    tests::common::{
        runner::{DropInbound, NetworkRunner, NodeAction, NodeChange},
        views,
    },
};

type DualKeyRunner = NetworkRunner<TestTypesDualKey>;
type StoredProposal = SignedProposal<TestTypesDualKey, QuorumProposalWrapper<TestTypesDualKey>>;

const NUM_NODES: usize = 5;
/// Above 5, because an epoch's root is 5 blocks before its boundary.
const EPOCH_HEIGHT: u64 = 10;
/// Epochs 1 and 2 are BLS; epoch 3 starts at block 21.
const SWITCH_EPOCH: EpochNumber = EpochNumber::new(3);
/// Block 35, in epoch 4: the run decides through a whole SLH-DSA epoch.
const TARGET_DECISIONS: usize = 35;
const MAX_RUNTIME: Duration = Duration::from_secs(300);

const VOTE1: &str = "vote1";
const VOTE2: &str = "vote2";
const TIMEOUT_VOTE: &str = "timeout vote";
const CERT1: &str = "certificate1";
const HIGH_QC: &str = "high qc";
const EPOCH_CHANGE_CERT1: &str = "epoch change certificate1";
const EPOCH_CHANGE_CERT2: &str = "epoch change certificate2";
const CATCHUP_EVIDENCE: &str = "catchup evidence";
const REVOTE: &str = "re-vote signature";
const REVOTE_CERT1: &str = "re-vote certificate1";
const JUSTIFY_QC: &str = "justify_qc";
const NEXT_EPOCH_JUSTIFY_QC: &str = "next_epoch_justify_qc";
const TIMEOUT_CERTIFICATE: &str = "timeout certificate";
const TIMEOUT_LOCK: &str = "timeout certificate lock";
const PROPOSAL_SIGNATURE: &str = "proposal signature";
const CERT2: &str = "cert2";

/// A network that switches keys at epoch 3 decides through epoch 4, and
/// every vote, certificate and proposal signature on the wire, every
/// certificate and signature of a stored proposal, and every stored Cert2 is
/// of the scheme of its epoch.
#[tokio::test(flavor = "multi_thread")]
async fn network_decides_across_the_key_switch() {
    let wire = Arc::new(Mutex::new(Forms::default()));
    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .drop_inbound(wire_tap(Arc::clone(&wire)))
        .build();
    runner.run().await.unwrap();

    assert_wire_forms(&wire);
    let stored = stored_forms(runner.node_storages()).await;
    stored.assert_of_their_epochs();
    for kind in [JUSTIFY_QC, PROPOSAL_SIGNATURE, CERT2] {
        stored.assert_seen_in_both_schemes(kind);
    }
    assert_last_bls_certificate_in_an_slh_dsa_proposal(runner.node_storages()).await;
}

/// The views a down node leads time out in BLS and in SLH-DSA epochs: the
/// network still decides, every message on the wire is of the scheme of its
/// epoch, with timeout votes of both schemes, and the timeout certificates the
/// next proposals carry are of the schemes of their epochs, both among them.
#[tokio::test(flavor = "multi_thread")]
async fn timeouts_form_certificates_on_each_side_of_the_switch() {
    /// Leads views 4, 9, 14, ...: views 24 (epoch 2) and 29 (epoch 3) time out.
    const DOWN_NODE: usize = 4;
    let wire = Arc::new(Mutex::new(Forms::default()));
    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .down_nodes([DOWN_NODE].into())
        .drop_inbound(wire_tap(Arc::clone(&wire)))
        .build();
    runner.run().await.unwrap();

    assert_wire_timeout_forms(&wire);
    let stored = stored_forms(runner.node_storages()).await;
    stored.assert_of_their_epochs();
    stored.assert_seen_in_both_schemes(TIMEOUT_CERTIFICATE);
}

/// A node restarted with its storage after the first SLH-DSA blocks decided
/// resumes on the certificates of both schemes it stored, and decides again
/// on the same chain.
#[tokio::test(flavor = "multi_thread")]
async fn node_restarts_after_the_key_switch_with_stored_certificates() {
    /// Block 24, in epoch 3: no view fails, so views are blocks.
    const RESTART_VIEW: u64 = 24;
    /// Led view 24, which has decided, and next leads view 29.
    const RESTARTING_NODE: usize = 4;
    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .persistent_storage(true)
        .node_changes(vec![(
            RESTART_VIEW,
            vec![NodeChange {
                idx: RESTARTING_NODE,
                action: NodeAction::Restart,
            }],
        )])
        .build();
    runner.run().await.unwrap();

    let storage = &runner.node_storages()[RESTARTING_NODE];
    assert_anchored_after_switch(RESTARTING_NODE, storage, ViewNumber::new(RESTART_VIEW)).await;
    let stored = stored_forms(std::slice::from_ref(storage)).await;
    stored.assert_of_their_epochs();
    for kind in [JUSTIFY_QC, CERT2] {
        stored.assert_seen_in_both_schemes(kind);
    }
}

/// A node offline from epoch 2 to epoch 4 resumes from its BLS anchor,
/// catches up across the switch and decides on the same chain.
#[tokio::test(flavor = "multi_thread")]
async fn node_offline_over_the_key_switch_catches_up() {
    /// Block 12, in epoch 2.
    const SHUTDOWN_VIEW: u64 = 12;
    /// Block 32, in epoch 4: from view 16 one view in five times out.
    const RESTART_VIEW: u64 = 37;
    /// Leads view 16, 21, 26, 31 and 36 while offline, and next leads view 41.
    const OFFLINE_NODE: usize = 1;
    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .persistent_storage(true)
        .expected_failed_views(views([16, 21, 26, 31, 36]))
        .node_changes(vec![
            (
                SHUTDOWN_VIEW,
                vec![NodeChange {
                    idx: OFFLINE_NODE,
                    action: NodeAction::Shutdown,
                }],
            ),
            (
                RESTART_VIEW,
                vec![NodeChange {
                    idx: OFFLINE_NODE,
                    action: NodeAction::Restart,
                }],
            ),
        ])
        .build();
    runner.run().await.unwrap();

    let storage = &runner.node_storages()[OFFLINE_NODE];
    assert_anchored_after_switch(OFFLINE_NODE, storage, ViewNumber::new(RESTART_VIEW)).await;
    stored_forms(std::slice::from_ref(storage))
        .await
        .assert_of_their_epochs();
}

/// A node that starts fresh in epoch 4 catches up from genesis through the
/// switch and decides on the same chain.
///
/// The run checks views 1 to 43. View 44, the first the late node leads after
/// it starts, is left out: the node starts only 5 views before it, too late to
/// lead it in a network of this size with BLS keys alone too.
#[tokio::test(flavor = "multi_thread")]
async fn node_started_after_the_key_switch_catches_up_from_genesis() {
    /// Leads views 4, 9, ..., 39 while offline, and next leads view 44.
    const LATE_NODE: usize = 4;
    /// Times out, so the node starts once view 40, block 32 in epoch 4, has
    /// decided.
    const START_VIEW: u64 = 39;
    let mut runner = DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .expected_failed_views(views((4..=START_VIEW).step_by(NUM_NODES)))
        .node_changes(vec![(
            START_VIEW,
            vec![NodeChange {
                idx: LATE_NODE,
                action: NodeAction::Start,
            }],
        )])
        .build();
    runner.run().await.unwrap();

    let storage = &runner.node_storages()[LATE_NODE];
    assert_anchored_after_switch(LATE_NODE, storage, ViewNumber::new(START_VIEW)).await;
    stored_forms(std::slice::from_ref(storage))
        .await
        .assert_of_their_epochs();
}

/// Every validator of a dual-key network carries its real address, so the
/// first epoch change would heal a partition: the runner refuses one.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "blocked_pairs")]
async fn dual_key_runner_rejects_blocked_pairs() {
    DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(1)
        .max_runtime(Duration::from_secs(60))
        .blocked_pairs([(0, 1)].into())
        .build()
        .run()
        .await
        .unwrap();
}

/// Every validator of a dual-key network keeps the address it started with,
/// so a node moved by `RestartAt` would be unreachable under its SLH-DSA key:
/// the runner refuses the move.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "RestartAt")]
async fn dual_key_runner_rejects_restart_at() {
    let new_addr = NetAddr::Inet(
        std::net::Ipv4Addr::LOCALHOST.into(),
        test_utils::reserve_tcp_port().expect("OS should have ephemeral ports available"),
    );
    DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(*SWITCH_EPOCH)
        .target_decisions(1)
        .max_runtime(Duration::from_secs(60))
        .node_changes(vec![(
            1,
            vec![NodeChange {
                idx: 0,
                action: NodeAction::RestartAt(new_addr),
            }],
        )])
        .build()
        .run()
        .await
        .unwrap();
}

/// Epochs 1 and 2 run on the stake tables set at genesis, so a key switch
/// before epoch 3 is refused.
#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "key_switch_epoch")]
async fn dual_key_runner_rejects_a_switch_before_epoch_3() {
    DualKeyRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(2)
        .target_decisions(1)
        .max_runtime(Duration::from_secs(60))
        .build()
        .run()
        .await
        .unwrap();
}

/// The scheme of the stake table of `epoch`; no epoch is the genesis stake
/// table's.
fn scheme_of(epoch: Option<EpochNumber>) -> SchemeId {
    match epoch {
        Some(epoch) if epoch >= SWITCH_EPOCH => SchemeId::SlhDsa,
        _ => SchemeId::Bls,
    }
}

fn signature_scheme(signature: &ConsensusSignature) -> SchemeId {
    match signature {
        ConsensusSignature::Bls(_) => SchemeId::Bls,
        ConsensusSignature::SlhDsa(_) => SchemeId::SlhDsa,
        ConsensusSignature::Dual(..) => panic!("a dual signature in a run without an upgrade"),
        ConsensusSignature::Placeholder => panic!("a placeholder signature on a consensus message"),
    }
}

fn certificate_scheme(certificate: &ConsensusQc) -> SchemeId {
    match certificate {
        ConsensusQc::Bls(..) => SchemeId::Bls,
        ConsensusQc::SlhDsa(_) => SchemeId::SlhDsa,
        ConsensusQc::Dual(..) => panic!("a dual certificate in a run without an upgrade"),
        ConsensusQc::SlhDsaDigest(_) => panic!("a certificate without signatures on the wire"),
    }
}

/// Every message on the wire was of the scheme of its epoch; votes and
/// proposal signatures of both schemes were seen, and so was a
/// `next_epoch_justify_qc`.
fn assert_wire_forms(wire: &Mutex<Forms>) {
    let wire = wire.lock().unwrap();
    wire.assert_of_their_epochs();
    for kind in [VOTE1, VOTE2, PROPOSAL_SIGNATURE] {
        wire.assert_seen_in_both_schemes(kind);
    }
    wire.assert_seen(NEXT_EPOCH_JUSTIFY_QC);
}

/// Every message on the wire was of the scheme of its epoch, and timeout
/// votes of both schemes were seen.
fn assert_wire_timeout_forms(wire: &Mutex<Forms>) {
    let wire = wire.lock().unwrap();
    wire.assert_of_their_epochs();
    wire.assert_seen_in_both_schemes(TIMEOUT_VOTE);
}

/// A drop predicate that drops nothing, and notes the scheme of every vote,
/// timeout vote, re-vote, certificate and proposal a node receives: their
/// signatures and the certificates they carry, catchup evidence included.
fn wire_tap(forms: Arc<Mutex<Forms>>) -> DropInbound<TestTypesDualKey> {
    Arc::new(move |_node, message| {
        let MessageType::Consensus(message) = &message.message_type else {
            return false;
        };
        let mut forms = forms.lock().unwrap();
        match message {
            ConsensusMessage::Vote1(vote) => forms.note_vote(VOTE1, &vote.vote),
            ConsensusMessage::Vote2(vote) => forms.note_vote(VOTE2, vote),
            ConsensusMessage::TimeoutVote(vote) => {
                forms.note_vote(TIMEOUT_VOTE, &vote.vote);
                if let Some(evidence) = &vote.evidence {
                    forms.note_catchup_evidence(evidence);
                }
            },
            ConsensusMessage::TimeoutVote3(vote) => forms.note_timeout_vote3(vote),
            ConsensusMessage::Proposal(proposal) => forms.note_wire_proposal(&proposal.proposal),
            ConsensusMessage::TimeoutCertificate(certificate) => {
                forms.note_certificate(TIMEOUT_CERTIFICATE, certificate)
            },
            ConsensusMessage::TimeoutCertificate3(certificate) => forms.note_timeout3(certificate),
            ConsensusMessage::Certificate1(certificate, _) => {
                forms.note_certificate(CERT1, certificate)
            },
            ConsensusMessage::Certificate2(certificate, _) => {
                forms.note_certificate(CERT2, certificate)
            },
            ConsensusMessage::HighQc(certificate) => forms.note_certificate(HIGH_QC, certificate),
            ConsensusMessage::EpochChange(change) => {
                forms.note_certificate(EPOCH_CHANGE_CERT1, &change.cert1);
                forms.note_certificate(EPOCH_CHANGE_CERT2, &change.cert2);
                forms.note_certificate(JUSTIFY_QC, &change.proposal.justify_qc);
                if let Some(certificate) = &change.proposal.next_epoch_justify_qc {
                    forms.note_certificate(NEXT_EPOCH_JUSTIFY_QC, certificate);
                }
            },
            ConsensusMessage::ReVote(revote) => forms.note_revote(revote),
            _ => {},
        }
        false
    })
}

/// The schemes of the certificates and signatures in `storages`: of each
/// stored proposal its `justify_qc`, `next_epoch_justify_qc`, timeout
/// certificate and signature, and each stored Cert2.
async fn stored_forms(storages: &[TestStorage<TestTypesDualKey>]) -> Forms {
    let mut forms = Forms::default();
    for storage in storages {
        for proposal in storage.proposals_cloned().await.values() {
            forms.note_stored_proposal(proposal);
        }
        for cert2 in storage.cert2s().await {
            forms.note_certificate(CERT2, &cert2);
        }
    }
    forms
}

/// Some node stored a proposal of [`SWITCH_EPOCH`] whose `justify_qc` is of
/// the epoch before, and every such `justify_qc` is BLS: the last BLS
/// certificate accepted inside an SLH-DSA proposal.
async fn assert_last_bls_certificate_in_an_slh_dsa_proposal(
    storages: &[TestStorage<TestTypesDualKey>],
) {
    let mut found = Vec::new();
    for (node, storage) in storages.iter().enumerate() {
        for (view, proposal) in storage.proposals_cloned().await {
            let proposal = &proposal.data.proposal;
            if proposal.epoch == Some(SWITCH_EPOCH)
                && proposal.justify_qc.epoch() == Some(SWITCH_EPOCH - 1)
            {
                let scheme = proposal
                    .justify_qc
                    .signatures
                    .as_ref()
                    .map(certificate_scheme);
                found.push((node, view, scheme));
            }
        }
    }
    assert!(
        !found.is_empty(),
        "no node stored a proposal of epoch {SWITCH_EPOCH} on a justify_qc of the epoch before"
    );
    assert!(
        found
            .iter()
            .all(|(.., scheme)| *scheme == Some(SchemeId::Bls)),
        "a justify_qc of the last BLS epoch is not BLS: {found:?}"
    );
}

/// `node` decided past `view`, and its newest decided leaf is of an SLH-DSA
/// epoch, certified with SLH-DSA.
async fn assert_anchored_after_switch(
    node: usize,
    storage: &TestStorage<TestTypesDualKey>,
    view: ViewNumber,
) {
    let (anchor, certificate) = storage
        .anchor_leaf()
        .await
        .unwrap_or_else(|| panic!("node {node} has no decided anchor"));
    assert!(
        anchor.view_number() > view,
        "node {node} decided nothing after view {view}: its anchor is at view {}",
        anchor.view_number()
    );
    let epoch = anchor.epoch(EPOCH_HEIGHT);
    assert!(
        epoch >= Some(SWITCH_EPOCH),
        "node {node}'s anchor at view {} is of epoch {epoch:?}, before the switch",
        anchor.view_number()
    );
    assert_eq!(
        certificate.signatures.as_ref().map(certificate_scheme),
        Some(SchemeId::SlhDsa),
        "node {node}'s anchor certificate"
    );
}

/// The schemes certificates and signatures were seen in, by kind, and those
/// of another scheme than their epoch's.
#[derive(Default)]
struct Forms {
    seen: HashMap<(&'static str, SchemeId), usize>,
    wrong: Vec<String>,
}

impl Forms {
    fn note(
        &mut self,
        kind: &'static str,
        view: ViewNumber,
        epoch: Option<EpochNumber>,
        scheme: SchemeId,
    ) {
        let expected = scheme_of(epoch);
        if scheme != expected {
            self.wrong.push(format!(
                "{kind} at view {view} of epoch {epoch:?} is {scheme:?}, not {expected:?}"
            ));
        }
        *self.seen.entry((kind, scheme)).or_default() += 1;
    }

    /// A vote's key, and its signature, which must be of the key's scheme.
    fn note_vote<D>(&mut self, kind: &'static str, vote: &SimpleVote<TestTypesDualKey, D>)
    where
        D: Voteable<TestTypesDualKey> + HasEpoch,
    {
        let (key, signature) = &vote.signature;
        self.note(kind, vote.view_number, vote.epoch(), key.scheme());
        if signature_scheme(signature) != key.scheme() {
            self.wrong.push(format!(
                "{kind} at view {} is signed with another scheme than its key's",
                vote.view_number
            ));
        }
    }

    /// The genesis certificate has no signatures, and is skipped.
    fn note_certificate<D, Q>(
        &mut self,
        kind: &'static str,
        certificate: &SimpleCertificate<TestTypesDualKey, D, Q>,
    ) where
        D: Voteable<TestTypesDualKey> + HasEpoch + 'static,
        Q: Threshold<TestTypesDualKey>,
    {
        let view = certificate.view_number;
        match &certificate.signatures {
            Some(signatures) => self.note(
                kind,
                view,
                certificate.epoch(),
                certificate_scheme(signatures),
            ),
            None if view == ViewNumber::genesis() => {},
            None => self
                .wrong
                .push(format!("{kind} at view {view} has no signatures")),
        }
    }

    /// Every signer group of a timeout certificate, and the certificate of
    /// its lock.
    fn note_timeout3(&mut self, certificate: &TimeoutCertificate3<TestTypesDualKey>) {
        let view = certificate.view_number;
        let epoch = Some(certificate.epoch);
        let groups = std::iter::once(&certificate.latest.signatures)
            .chain(certificate.earlier.iter().map(|group| &group.signatures));
        for signatures in groups {
            self.note(
                TIMEOUT_CERTIFICATE,
                view,
                epoch,
                certificate_scheme(signatures),
            );
        }
        if let Some(lock) = &certificate.latest.lock_cert {
            self.note_certificate(TIMEOUT_LOCK, lock);
        }
    }

    /// A timeout vote that signs its signer's lock: its key, its signature,
    /// which must be of the key's scheme, and its lock's certificate.
    fn note_timeout_vote3(&mut self, vote: &TimeoutVoteMessage3<TestTypesDualKey>) {
        self.note(
            TIMEOUT_VOTE,
            vote.view,
            Some(vote.epoch),
            vote.signer.scheme(),
        );
        if signature_scheme(&vote.signature) != vote.signer.scheme() {
            self.wrong.push(format!(
                "{TIMEOUT_VOTE} at view {} is signed with another scheme than its key's",
                vote.view
            ));
        }
        if let Some(lock) = &vote.lock {
            self.note_certificate(TIMEOUT_LOCK, lock);
        }
        if let Some(evidence) = &vote.evidence {
            self.note_catchup_evidence(evidence);
        }
    }

    /// The certificate a timeout vote carries to bring its peers forward.
    fn note_catchup_evidence(&mut self, evidence: &CatchupEvidence<TestTypesDualKey>) {
        match evidence {
            CatchupEvidence::Qc(certificate) => {
                self.note_certificate(CATCHUP_EVIDENCE, certificate)
            },
            CatchupEvidence::Tc(certificate) => {
                self.note_certificate(CATCHUP_EVIDENCE, certificate)
            },
            CatchupEvidence::Tc3(certificate) => self.note_timeout3(certificate),
        }
    }

    /// A re-vote request: its signature, which is of the scheme of the epoch
    /// whose last block it votes on again, and the certificates it carries.
    fn note_revote<S>(&mut self, message: &ReVoteMessage<TestTypesDualKey, S>) {
        let revote = &message.revote;
        self.note(
            REVOTE,
            revote.view,
            Some(revote.epoch),
            signature_scheme(&message.signature),
        );
        self.note_certificate(REVOTE_CERT1, &revote.cert1);
        if let Some(certificate) = &revote.timeout {
            self.note_timeout3(certificate);
        }
    }

    /// A proposal on the wire: its certificates and its signature.
    fn note_wire_proposal(
        &mut self,
        signed: &SignedProposal<TestTypesDualKey, WireProposal<TestTypesDualKey>>,
    ) {
        let proposal = &signed.data;
        self.note_certificate(JUSTIFY_QC, &proposal.justify_qc);
        if let Some(certificate) = &proposal.next_epoch_justify_qc {
            self.note_certificate(NEXT_EPOCH_JUSTIFY_QC, certificate);
        }
        match &proposal.view_change_evidence {
            Some(TimeoutEvidence::V2(certificate)) => {
                self.note_certificate(TIMEOUT_CERTIFICATE, certificate)
            },
            Some(TimeoutEvidence::V3(certificate)) => self.note_timeout3(certificate),
            None => {},
        }
        self.note(
            PROPOSAL_SIGNATURE,
            proposal.view_number,
            Some(proposal.epoch),
            signature_scheme(&signed.signature),
        );
    }

    fn note_stored_proposal(&mut self, stored: &StoredProposal) {
        let proposal = &stored.data.proposal;
        self.note_certificate(JUSTIFY_QC, &proposal.justify_qc);
        if let Some(certificate) = &proposal.next_epoch_justify_qc {
            self.note_certificate(NEXT_EPOCH_JUSTIFY_QC, certificate);
        }
        match &proposal.view_change_evidence {
            Some(ViewChangeEvidence2::Timeout(certificate)) => {
                self.note_certificate(TIMEOUT_CERTIFICATE, certificate)
            },
            Some(ViewChangeEvidence2::Timeout3(certificate)) => self.note_timeout3(certificate),
            Some(ViewChangeEvidence2::ViewSync(_)) => self.wrong.push(format!(
                "proposal at view {} carries a view sync certificate",
                proposal.view_number
            )),
            None => {},
        }
        self.note(
            PROPOSAL_SIGNATURE,
            proposal.view_number,
            proposal.epoch,
            signature_scheme(&stored.signature),
        );
    }

    fn assert_of_their_epochs(&self) {
        assert!(
            self.wrong.is_empty(),
            "certificates or signatures of another scheme than their epoch's: {:#?}",
            self.wrong
        );
    }

    fn assert_seen(&self, kind: &'static str) {
        assert!(
            self.seen.keys().any(|(seen, _)| *seen == kind),
            "no {kind} was seen; seen: {:?}",
            self.seen
        );
    }

    fn assert_seen_in_both_schemes(&self, kind: &'static str) {
        for scheme in [SchemeId::Bls, SchemeId::SlhDsa] {
            assert!(
                self.seen.contains_key(&(kind, scheme)),
                "no {kind} of {scheme:?} was seen; seen: {:?}",
                self.seen
            );
        }
    }
}
