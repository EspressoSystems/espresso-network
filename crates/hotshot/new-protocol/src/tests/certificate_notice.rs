//! A notice in place of a withheld certificate relay.
//!
//! In an epoch whose certificates are withheld, a node that obtains one
//! broadcasts a notice that names it, and a node that could not assemble it
//! asks an announcer for it. An epoch that relays sends no notices.
//!
//! The network tests make one node miss votes, as `certificate_relay` does,
//! where only a pulled certificate keeps that node in time. Each checks that
//! no node timed out a view, since a run passes with one node behind.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    traits::signature_key::SignatureKey,
    vote::HasViewNumber,
};
use serde_json::Value;

use super::certificate_fetch::{cert1_id, cert2_id};
use crate::{
    consensus::ConsensusOutput,
    message::{
        CertificateId, CertificateKind, ConsensusMessage, MessageType, RequestedCertificate,
        Unchecked,
    },
    tests::common::{
        runner::{DropInbound, TestRunner},
        utils::{ConsensusHarness, TestData},
    },
};

const NUM_NODES: usize = 5;
const VIEW_TIMEOUT: Duration = Duration::from_secs(6);
/// The node that misses votes.
const BLIND_NODE: usize = 4;
/// The view before one `BLIND_NODE` leads: the leader of a view is the node
/// whose index is the view modulo `NUM_NODES`.
const VIEW_BEFORE_LEADING: u64 = 8;

/// The model's interface, which defines the messages the Lean checker reads.
const INTERFACE_LEAN: &str =
    include_str!("../../../../../lean/new-protocol-spec/NewProtocolSpec/Interface.lean");

#[tokio::test]
async fn withheld_certificates_are_noticed_once() {
    let test_data = TestData::new(3).await;
    let mut harness = ConsensusHarness::new(0).await;
    harness
        .consensus
        .withhold_certificates_from(EpochNumber::genesis());
    let cert1 = cert1_id(&test_data.views[1].cert1);
    let cert2 = cert2_id(&test_data.views[1].cert2);

    lock_twice_and_obtain_cert2(&mut harness, &test_data).await;
    assert_eq!(noticed(&harness, cert1), 1, "the Cert1 the node locks on");
    assert_eq!(noticed(&harness, cert2), 1, "the Cert2 the node obtains");
    assert_eq!(relays(&harness), Vec::new(), "nothing is relayed");

    let noticed_once = notices(&harness);
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;
    harness.apply(test_data.views[0].cert2_input()).await;
    assert_eq!(
        notices(&harness),
        noticed_once,
        "neither a certificate again nor the Cert2 of a decided view is noticed"
    );
}

/// A node notices a certificate where it would relay it in an epoch that
/// relays, and an epoch that relays has no notices.
#[tokio::test]
async fn notices_replace_relays_one_for_one() {
    let test_data = TestData::new(3).await;

    let relaying = locked_twice(&test_data, None).await;
    let before_withheld = locked_twice(&test_data, Some(EpochNumber::genesis() + 1)).await;
    let withheld = locked_twice(&test_data, Some(EpochNumber::genesis())).await;

    let relayed = relays(&relaying);
    assert!(!relayed.is_empty());
    assert_eq!(notices(&relaying), Vec::new());
    assert_eq!(notices(&before_withheld), Vec::new());
    assert_eq!(relays(&before_withheld), relayed);
    assert_eq!(notices(&withheld), relayed);
}

/// The Lean checker reads the messages of a trace with a reader derived from
/// the model's `Message`, so a message it does not have makes the whole trace
/// unreadable. The model has no notices, so the trace writes none.
#[tokio::test]
async fn the_trace_writes_only_messages_the_checker_reads() {
    let test_data = TestData::new(3).await;
    let dir = tempfile::tempdir().unwrap();
    let mut harness = ConsensusHarness::new(0)
        .await
        .record_to(&dir.path().join("trace.jsonl"));
    harness
        .consensus
        .withhold_certificates_from(EpochNumber::genesis());

    lock_twice_and_obtain_cert2(&mut harness, &test_data).await;
    assert!(
        !notices(&harness).is_empty(),
        "setup: the node noticed certificates"
    );

    let sent = sent_messages(&harness.recorded());
    assert!(
        sent.contains("vote1"),
        "setup: the trace has the messages the node sent: {sent:?}"
    );
    assert!(
        !sent.contains("certNotice"),
        "the trace writes the notices: {sent:?}"
    );
    let readable = lean_messages();
    for name in &sent {
        assert!(
            readable.contains(name),
            "the trace writes `{name}`, which the checker's `Message` does not have: {readable:?}"
        );
    }
}

#[tokio::test]
async fn consensus_returns_a_certificate1_it_holds() {
    let test_data = TestData::new(3).await;
    let mut harness = ConsensusHarness::new(0).await;
    let cert1 = test_data.views[1].cert1.clone();
    harness.apply(test_data.views[1].cert1_input()).await;
    let id = cert1_id(&cert1);

    assert_eq!(
        harness.consensus.certificate(&id),
        Some(RequestedCertificate::Certificate1(cert1))
    );
    for other in other_ids(id, &test_data) {
        assert_eq!(harness.consensus.certificate(&other), None, "{other:?}");
    }
}

#[tokio::test]
async fn consensus_returns_a_certificate2_it_holds() {
    let test_data = TestData::new(3).await;
    let mut harness = ConsensusHarness::new(0).await;
    let cert2 = test_data.views[1].cert2.clone();
    harness.apply(test_data.views[1].cert2_input()).await;
    let id = cert2_id(&cert2);

    assert_eq!(
        harness.consensus.certificate(&id),
        Some(RequestedCertificate::Certificate2(cert2))
    );
    for other in other_ids(id, &test_data) {
        assert_eq!(harness.consensus.certificate(&other), None, "{other:?}");
    }
}

/// A leader that receives no vote1 of the view before its own cannot form the
/// `Certificate1` it proposes on, and no proposal brings it one. It asks a
/// peer that noticed the certificate, in time to propose.
#[tokio::test(flavor = "multi_thread")]
async fn leader_without_vote1s_proposes_on_a_pulled_certificate() {
    let received = Received::default();
    let blind = |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
        node == BLIND_NODE
            && matches!(
                message,
                ConsensusMessage::Vote1(vote) if *vote.view_number() == VIEW_BEFORE_LEADING
            )
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording(received.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(
        received.responses_to(BLIND_NODE).contains(&(
            CertificateKind::Certificate1,
            ViewNumber::new(VIEW_BEFORE_LEADING)
        )),
        "node {BLIND_NODE} pulled the Certificate1 of view {VIEW_BEFORE_LEADING}"
    );
}

/// A node that receives no vote2 at all forms no `Certificate2`, so no block
/// of its own decides. It decides each with a pulled one.
#[tokio::test(flavor = "multi_thread")]
async fn node_without_vote2s_decides_with_pulled_certificates() {
    let received = Received::default();
    let blind = |node, message: &ConsensusMessage<TestTypes, Unchecked>| {
        node == BLIND_NODE && matches!(message, ConsensusMessage::Vote2(_))
    };

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(12)
        .view_timeout(VIEW_TIMEOUT)
        // A run decides about a view per second. A node that never decides
        // fails the run when this runs out.
        .max_runtime(Duration::from_secs(60))
        .withhold_certificates_from(EpochNumber::genesis())
        .drop_inbound(recording(received.clone(), blind))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    assert!(
        received
            .responses_to(BLIND_NODE)
            .iter()
            .any(|(kind, _)| *kind == CertificateKind::Certificate2),
        "node {BLIND_NODE} pulled Certificate2s"
    );
}

/// Both certificates are noticed from the first withheld epoch on, and no
/// certificate of the epoch before, which relays them, is.
#[tokio::test(flavor = "multi_thread")]
async fn certificates_are_noticed_from_the_withheld_epoch() {
    let received = Received::default();

    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(10)
        .target_decisions(25)
        .view_timeout(VIEW_TIMEOUT)
        .withhold_certificates_from(EpochNumber::new(2))
        .drop_inbound(recording(received.clone(), |_, _| false))
        .build();
    runner.run().await.unwrap();
    assert_no_timeouts(&runner);

    let notices = received.notices();
    let of_epoch_1: Vec<_> = notices
        .iter()
        .filter(|id| id.epoch < EpochNumber::new(2))
        .collect();
    assert!(
        of_epoch_1.is_empty(),
        "certificates of a relayed epoch noticed: {of_epoch_1:?}"
    );
    for kind in [CertificateKind::Certificate1, CertificateKind::Certificate2] {
        assert!(
            notices.iter().any(|id| id.kind == kind),
            "no node received a notice of a {kind:?} of the withheld epochs"
        );
    }
}

/// Lock on the Cert1 of views 1 and 2, and obtain the Cert2 of view 2.
async fn lock_twice_and_obtain_cert2(harness: &mut ConsensusHarness, test_data: &TestData) {
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    for view in &test_data.views[0..2] {
        harness
            .apply_pair(view.proposal_input_consensus(&node_key))
            .await;
        harness.apply(view.block_reconstructed_input()).await;
    }
    harness.apply(test_data.views[1].cert1_input()).await;
    harness.apply(test_data.views[1].cert2_input()).await;
}

/// A node that withholds the certificates of `withheld_from` on, after
/// [`lock_twice_and_obtain_cert2`].
async fn locked_twice(
    test_data: &TestData,
    withheld_from: Option<EpochNumber>,
) -> ConsensusHarness {
    let mut harness = ConsensusHarness::new(0).await;
    if let Some(epoch) = withheld_from {
        harness.consensus.withhold_certificates_from(epoch);
    }
    lock_twice_and_obtain_cert2(&mut harness, test_data).await;
    harness
}

/// The certificates the node noticed, in order.
fn notices(harness: &ConsensusHarness) -> Vec<CertificateId<TestTypes>> {
    harness
        .outputs()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::SendCertificateNotice(id) => Some(*id),
            _ => None,
        })
        .collect()
}

/// How often the node noticed `id`.
fn noticed(harness: &ConsensusHarness, id: CertificateId<TestTypes>) -> usize {
    notices(harness)
        .into_iter()
        .filter(|noticed| *noticed == id)
        .count()
}

/// The ids of the certificates the node relayed, in order.
fn relays(harness: &ConsensusHarness) -> Vec<CertificateId<TestTypes>> {
    harness
        .outputs()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::SendCertificate1(cert) => Some(cert1_id(cert)),
            ConsensusOutput::SendCertificate2(cert) => Some(cert2_id(cert)),
            _ => None,
        })
        .collect()
}

/// Ids that differ from `id` in one field each.
fn other_ids(id: CertificateId<TestTypes>, test_data: &TestData) -> [CertificateId<TestTypes>; 4] {
    let kind = match id.kind {
        CertificateKind::Certificate1 => CertificateKind::Certificate2,
        CertificateKind::Certificate2 => CertificateKind::Certificate1,
    };
    [
        CertificateId { kind, ..id },
        CertificateId {
            view: id.view + 1,
            ..id
        },
        CertificateId {
            epoch: id.epoch + 1,
            ..id
        },
        CertificateId {
            leaf_commit: test_data.views[2].cert1.data.leaf_commit,
            ..id
        },
    ]
}

/// The names of the messages `trace` writes as sent, in any step.
fn sent_messages(trace: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in trace.lines().filter(|line| !line.starts_with('#')) {
        let line: Value = serde_json::from_str(line).expect("a trace line is JSON");
        collect_sent(&line, &mut names);
    }
    names
}

/// Adds the name of each `{"send":{"m":{"<name>": ...}}}` in `value` to `names`.
fn collect_sent(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            if let Some(Value::Object(message)) = fields.get("send").and_then(|send| send.get("m"))
            {
                names.extend(message.keys().cloned());
            }
            for field in fields.values() {
                collect_sent(field, names);
            }
        },
        Value::Array(items) => {
            for item in items {
                collect_sent(item, names);
            }
        },
        _ => {},
    }
}

/// The constructors of the model's `Message`, the names the checker reads.
fn lean_messages() -> BTreeSet<String> {
    let body = INTERFACE_LEAN
        .split("inductive Message where")
        .nth(1)
        .expect("Interface.lean defines Message");
    let body = body.split("deriving").next().unwrap_or(body);
    let names: BTreeSet<String> = body
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("| "))
        .filter_map(|line| line.split([' ', '(']).next())
        .map(str::to_string)
        .collect();
    assert!(!names.is_empty(), "found no constructors of Message");
    names
}

fn assert_no_timeouts(runner: &TestRunner) {
    for (node, timed_out) in runner.node_timeouts().iter().enumerate() {
        assert!(timed_out.is_empty(), "node {node} timed out {timed_out:?}");
    }
}

/// What the nodes received of the messages that pull certificates.
#[derive(Clone, Default)]
struct Received(Arc<Mutex<ReceivedLog>>);

#[derive(Default)]
struct ReceivedLog {
    notices: Vec<CertificateId<TestTypes>>,
    /// The kind and view of each certificate a node received as a response,
    /// by node.
    responses: Vec<(usize, CertificateKind, ViewNumber)>,
}

impl Received {
    fn notices(&self) -> Vec<CertificateId<TestTypes>> {
        self.0.lock().unwrap().notices.clone()
    }

    fn responses_to(&self, node: usize) -> BTreeSet<(CertificateKind, ViewNumber)> {
        self.0
            .lock()
            .unwrap()
            .responses
            .iter()
            .filter(|(to, ..)| *to == node)
            .map(|(_, kind, view)| (*kind, *view))
            .collect()
    }

    fn record(&self, node: usize, message: &ConsensusMessage<TestTypes, Unchecked>) {
        let mut log = self.0.lock().unwrap();
        match message {
            ConsensusMessage::CertificateNotice(id) => log.notices.push(*id),
            ConsensusMessage::CertificateResponse(RequestedCertificate::Certificate1(cert)) => {
                log.responses
                    .push((node, CertificateKind::Certificate1, cert.view_number()));
            },
            ConsensusMessage::CertificateResponse(RequestedCertificate::Certificate2(cert)) => {
                log.responses
                    .push((node, CertificateKind::Certificate2, cert.view_number()));
            },
            _ => {},
        }
    }
}

/// Records what each node receives into `received`, and drops the messages
/// `blind` names.
fn recording(
    received: Received,
    blind: impl Fn(usize, &ConsensusMessage<TestTypes, Unchecked>) -> bool + Send + Sync + 'static,
) -> DropInbound {
    Arc::new(move |node, message| {
        let MessageType::Consensus(message) = &message.message_type else {
            return false;
        };
        received.record(node, message);
        blind(node, message)
    })
}
