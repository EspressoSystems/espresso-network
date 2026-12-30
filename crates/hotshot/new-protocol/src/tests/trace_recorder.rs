//! What the recorder writes of a run beyond its inputs and outputs.
//!
//! A checker reads a certificate as held from the step that receives it, and
//! leaves a run out, or reads it by fewer rules, on the notes the recorder
//! writes. These tests record a run to a file and read the trace back.

use std::path::{Path, PathBuf};

use hotshot_example_types::node_types::TestTypes;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    signature_key::BLSPubKey,
    simple_certificate::TimeoutEvidence,
    traits::signature_key::SignatureKey,
};
use serde_json::{Value, json};
use versions::{NEW_PROTOCOL_VERSION, TIMEOUT_EPOCH_VERSION, Version};

use super::common::utils::{
    ConsensusHarness, TestData, build_timeout_cert3_with_lock, carrying_timeout_cert, trace_steps,
};
use crate::{
    cert_verifier::ValidCert,
    consensus::{ConsensusInput, ConsensusOutput},
    helpers::pin_test_version,
    message::{ReVote, ReVoteMessage},
    storage::ActionKind,
    tests::common::signing::test_signer,
    trace::{BEFORE_CERTIFICATE_RULE, Outcome, Recorder},
};

const EPOCH_HEIGHT: u64 = 10;

/// A node at `version` that records its run to a file of its own. The rest of
/// the test builds its data at that version too.
async fn recorded_node(version: Version) -> (ConsensusHarness, tempfile::TempDir) {
    pin_test_version(version);
    let dir = tempfile::tempdir().unwrap();
    let harness = ConsensusHarness::new_with_epoch_height(0, EPOCH_HEIGHT)
        .await
        .record_to(&dir.path().join("trace.jsonl"));
    (harness, dir)
}

/// The trace of a node that receives nothing but a timeout certificate of
/// `epoch` whose signers are locked on the block of view 1, in epoch 1, and
/// whether the node kept that lock's certificate.
async fn trace_of_a_timeout_certificate(epoch: EpochNumber) -> (String, bool) {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    // The certificate reaches consensus as already verified, so any committee
    // can sign it. The mock membership has none for a later epoch.
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(EpochNumber::new(2))
        .unwrap();
    let tc = TimeoutEvidence::V3(build_timeout_cert3_with_lock(
        ViewNumber::new(25),
        epoch,
        Some(test_data.views[0].cert1.clone()),
        &membership,
    ));
    harness
        .apply(ConsensusInput::TimeoutCertificate(ValidCert::new(
            tc, epoch,
        )))
        .await;
    let kept = harness.consensus.cert1_at(ViewNumber::new(1)).is_some();
    (harness.recorded(), kept)
}

/// A timeout certificate's lock of its own epoch or the one before is
/// verified and kept, so it is written as a `Certificate1` received.
#[tokio::test]
async fn recent_lock_of_a_timeout_certificate_is_written_as_received() {
    let (trace, kept) = trace_of_a_timeout_certificate(EpochNumber::new(2)).await;
    assert!(kept, "setup: the node keeps the lock's certificate");
    assert_eq!(trace_steps(&trace, "timeoutCertificate"), 1);
    assert_eq!(trace_steps(&trace, "certificate1"), 1);
}

/// An earlier lock's certificate is not verified and not kept, so no
/// `Certificate1` is written for it.
#[tokio::test]
async fn stale_lock_of_a_timeout_certificate_is_not_written_as_received() {
    let (trace, kept) = trace_of_a_timeout_certificate(EpochNumber::new(3)).await;
    assert!(
        !kept,
        "setup: the node does not keep the lock's certificate"
    );
    assert_eq!(trace_steps(&trace, "timeoutCertificate"), 1);
    assert_eq!(trace_steps(&trace, "certificate1"), 0);
}

/// The trace of a node of `epoch` that receives a re-vote request of epoch 1
/// for view 3, carrying the certificate of view 1 and the timeout certificate
/// of view 2.
async fn trace_of_a_revote(epoch: EpochNumber) -> String {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    harness.set_view(ViewNumber::new(1), epoch);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(EpochNumber::new(1))
        .unwrap();
    let revote = ReVote {
        view: ViewNumber::new(3),
        epoch: EpochNumber::new(1),
        cert1: test_data.views[0].cert1.clone(),
        timeout: Some(build_timeout_cert3_with_lock(
            ViewNumber::new(2),
            EpochNumber::new(1),
            None,
            &membership,
        )),
    };
    let (_, key) = BLSPubKey::generated_from_seed_indexed([0; 32], 1);
    harness
        .apply(ConsensusInput::ReVote(
            ReVoteMessage::new(revote, &test_signer(&key)).unwrap(),
        ))
        .await;
    let taken = epoch == EpochNumber::new(1);
    assert_eq!(
        harness.consensus.cert1_at(ViewNumber::new(1)).is_some(),
        taken,
        "setup: the node keeps the request's certificate unless it refuses the request"
    );
    assert_eq!(
        harness
            .consensus
            .timeout_cert_at(ViewNumber::new(3))
            .is_some(),
        taken,
        "setup: and likewise its timeout certificate"
    );
    harness.recorded()
}

/// The certificates a re-vote request carries are written as received when the
/// node takes the request.
#[tokio::test]
async fn revote_taken_has_its_certificates_recorded() {
    let trace = trace_of_a_revote(EpochNumber::new(1)).await;
    assert_eq!(trace_steps(&trace, "certificate1"), 1);
    assert_eq!(trace_steps(&trace, "timeoutCertificate"), 1);
}

/// A node refuses a re-vote request of an epoch earlier than its own and
/// keeps none of the certificates it carries, so none is written as received.
#[tokio::test]
async fn revote_refused_has_none_of_its_certificates_recorded() {
    let trace = trace_of_a_revote(EpochNumber::new(2)).await;
    assert_eq!(
        trace_steps(&trace, "revote"),
        1,
        "setup: the request is recorded"
    );
    assert_eq!(trace_steps(&trace, "certificate1"), 0);
    assert_eq!(trace_steps(&trace, "timeoutCertificate"), 0);
}

/// The trace of a node at `version` that receives the proposal of view 1.
async fn trace_of_a_proposal(version: Version) -> String {
    let (mut harness, _dir) = recorded_node(version).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness.recorded()
}

/// A proposal the node takes has its timeout certificate written as received.
#[tokio::test]
async fn taken_proposal_has_its_timeout_certificate_recorded() {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let (proposal, share) = test_data.views[0].proposal_input_consensus(&node_key);
    let membership = harness
        .membership_coordinator
        .membership_for_epoch(EpochNumber::new(1))
        .unwrap();
    let tc = TimeoutEvidence::V3(build_timeout_cert3_with_lock(
        ViewNumber::genesis(),
        EpochNumber::new(1),
        None,
        &membership,
    ));
    harness
        .apply_pair((carrying_timeout_cert(proposal, tc), share))
        .await;
    assert!(
        harness
            .consensus
            .proposals()
            .live(ViewNumber::new(1))
            .is_some(),
        "setup: the node took the proposal"
    );
    assert!(
        harness
            .consensus
            .timeout_cert_at(ViewNumber::new(1))
            .is_some(),
        "setup: and kept its timeout certificate"
    );
    let trace = harness.recorded();
    assert_eq!(trace_steps(&trace, "timeoutCertificate"), 1);
}

/// A node at a view before the certificate rule marks the run, even with no
/// timeout in it.
#[tokio::test]
async fn input_before_the_certificate_rule_marks_the_run() {
    let trace = trace_of_a_proposal(NEW_PROTOCOL_VERSION).await;
    assert!(trace.lines().any(|l| l == BEFORE_CERTIFICATE_RULE));
}

/// A run under the certificate rule is not marked, and one without a restart
/// has none noted.
#[tokio::test]
async fn run_under_the_certificate_rule_without_a_restart_has_neither_note() {
    let trace = trace_of_a_proposal(TIMEOUT_EPOCH_VERSION).await;
    assert_eq!(
        trace_steps(&trace, "proposal"),
        1,
        "setup: the run was recorded"
    );
    assert!(!trace.lines().any(|l| l == BEFORE_CERTIFICATE_RULE));
    assert!(!trace.lines().any(|l| l.starts_with("# placed")));
}

/// A node resumed as after a restart has that noted as a placement before its
/// next step, with the last view it is barred from, which need not be the
/// last one it acted in.
#[tokio::test]
async fn restart_is_noted_as_a_placement() {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness.resume_from_restart(
        ViewNumber::genesis(),
        ViewNumber::new(10),
        ViewNumber::new(3),
    );
    harness.apply(test_data.views[0].cert1_input()).await;
    let trace = harness.recorded();
    let lines: Vec<&str> = trace.lines().collect();
    let note = lines
        .iter()
        .position(|l| l.starts_with("# placed restart after view 9 (at step "))
        .expect("the restart is noted with the view it bars up to");
    assert_eq!(
        trace_steps(&lines[..note].join("\n"), "certificate1"),
        1,
        "setup: the proposal's parent certificate was received before the restart"
    );
    assert_eq!(
        trace_steps(&lines[note..].join("\n"), "certificate1"),
        1,
        "the note comes before the step taken after the restart"
    );
}

/// The trace of a node that takes the proposal of view 1 and then two timers
/// for that view, its timeout vote held back for storage throughout.
async fn trace_of_two_timers() -> String {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    harness
        .apply_pair(test_data.views[0].proposal_input_consensus(&node_key))
        .await;
    harness.defer_action(ViewNumber::new(1), ActionKind::Timeout);
    harness
        .apply(ConsensusInput::Timeout(ViewNumber::new(1)))
        .await;
    harness
        .apply(ConsensusInput::TimeoutOneHonest(ViewNumber::new(1)))
        .await;
    assert!(
        !harness
            .outputs()
            .iter()
            .any(|o| matches!(o, ConsensusOutput::SendTimeoutVote(..))),
        "setup: the timeout vote is still held back"
    );
    harness.recorded()
}

/// The lines of `trace` that are steps or dropped inputs, as JSON.
fn events(trace: &str) -> Vec<Value> {
    trace
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| serde_json::from_str(l).expect("a line of a trace is JSON"))
        .collect()
}

/// What a line of a trace says beyond its input and outputs.
fn notes(event: &Value) -> &Value {
    event
        .get("consensus")
        .or_else(|| event.get("dropped"))
        .map(|body| &body["notes"])
        .expect("a line is a step or a dropped input")
}

/// The actions of `kind` for view 1 that `event` says were held back, each
/// as the writes it waits for.
fn held_back(event: &Value, kind: &str) -> Vec<Value> {
    notes(event)["held"]
        .as_array()
        .expect("the actions held back are a list")
        .iter()
        .filter(|held| held["kind"] == kind && held["view"] == 1 && held["epoch"] == 1)
        .map(|held| held["waits"].clone())
        .collect()
}

/// A certificate written as received just before the message that carried it
/// is marked as taken with it. A vote held back for storage is written in the
/// step that held it back, with the writes it waits for.
#[tokio::test]
async fn joined_steps_and_held_back_votes_are_written() {
    let trace = trace_of_a_proposal(TIMEOUT_EPOCH_VERSION).await;
    let events = events(&trace);
    let joined = events
        .iter()
        .position(|e| notes(e)["joined"] == true)
        .expect("the parent's certificate is taken with the proposal");
    assert!(events[joined]["consensus"]["input"]["certificate1"].is_object());
    assert!(events[joined + 1]["consensus"]["input"]["proposal"].is_object());
    assert_eq!(notes(&events[joined + 1])["joined"], false);

    let held: Vec<Value> = events.iter().flat_map(|e| held_back(e, "vote1")).collect();
    assert_eq!(
        held,
        [json!([{ "action": { "v": 1, "kind": "vote" } }])],
        "the vote1 waits for its action to be stored: the proposal already is"
    );
}

/// Storage confirming a write is a line of its own, with what it confirmed
/// and what the node released on it.
#[tokio::test]
async fn storage_confirmation_is_a_line_with_what_it_released() {
    let trace = trace_of_a_proposal(TIMEOUT_EPOCH_VERSION).await;
    let events = events(&trace);
    let confirmed = |write: &str| {
        events
            .iter()
            .filter(|e| e["dropped"]["kind"]["stored"]["w"][write]["v"] == 1)
            .collect::<Vec<_>>()
    };
    let votes = |event: &Value| {
        event["dropped"]["output"]
            .as_array()
            .expect("the outputs are a list")
            .iter()
            .filter(|o| o["send"]["m"]["vote1"].is_object())
            .count()
    };
    let action = confirmed("action");
    let proposal = confirmed("proposal");
    assert_eq!((action.len(), proposal.len()), (1, 1));
    assert_eq!(
        action[0]["dropped"]["kind"]["stored"]["w"]["action"]["kind"],
        "vote"
    );
    assert!(proposal[0]["dropped"]["kind"]["stored"]["w"]["proposal"]["c"].is_string());
    assert_eq!(
        votes(action[0]) + votes(proposal[0]),
        1,
        "the vote1 is released on the confirmation of the last write it waits for"
    );
}

/// A timer for a view whose timeout vote is held back already is answered by
/// that vote, so the vote is written as held back at each timer's step.
#[tokio::test]
async fn timeout_vote_held_back_is_written_at_every_timer() {
    let trace = trace_of_two_timers().await;
    let events = events(&trace);
    let timers: Vec<&Value> = events
        .iter()
        .filter(|e| {
            let input = &e["consensus"]["input"];
            input["timeout"].is_object() || input["timeoutOneHonest"].is_object()
        })
        .collect();
    assert_eq!(timers.len(), 2);
    for timer in timers {
        assert_eq!(
            held_back(timer, "timeout"),
            [json!([{ "action": { "v": 1, "kind": "timeout" } }])]
        );
    }
}

/// A proposal that arrives before the node's share of it is parked, and
/// consensus does not hold it. It is written as a dropped input, and as a
/// step only once the share pairs with it.
#[tokio::test]
async fn parked_proposal_is_a_step_only_once_paired() {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let (proposal, share) = test_data.views[0].proposal_input_consensus(&node_key);

    harness.apply(proposal).await;
    assert!(
        harness
            .consensus
            .proposals()
            .at(ViewNumber::new(1))
            .next()
            .is_none(),
        "setup: the node does not hold the proposal without its share"
    );
    harness.apply(share).await;

    let trace = harness.recorded();
    let events = events(&trace);
    let parked = events
        .iter()
        .position(|e| e["dropped"]["kind"]["other"]["name"] == "Proposal")
        .expect("the parked proposal is a dropped input");
    let paired = events
        .iter()
        .position(|e| e["consensus"]["input"]["proposal"]["share"].is_object())
        .expect("the paired proposal is a step");
    assert!(parked < paired);
    assert_eq!(trace_steps(&trace, "proposal"), 1);
}

/// A parked proposal adopted on the parent certificate of a proposal the same
/// input pairs is a step before the paired one, which is the step the
/// outputs are written with.
#[tokio::test]
async fn adopted_parent_is_a_step_before_the_proposal_pairing_adopts_it_on() {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(2, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let (parent, _) = test_data.views[0].proposal_input_consensus(&node_key);
    let (child, share) = test_data.views[1].proposal_input_consensus(&node_key);

    harness.apply(parent).await;
    harness.apply(share).await;
    harness.apply(child).await;
    assert!(
        harness
            .consensus
            .proposals()
            .at(ViewNumber::new(1))
            .next()
            .is_some(),
        "setup: the parked parent is adopted"
    );

    let trace = harness.recorded();
    let events = events(&trace);
    let view_of = |e: &Value| e["consensus"]["input"]["proposal"]["p"]["viewNumber"].clone();
    let adopted = events
        .iter()
        .position(|e| view_of(e) == 1)
        .expect("the adopted parent is a step");
    let paired = events
        .iter()
        .position(|e| view_of(e) == 2)
        .expect("the paired child is a step");
    assert!(adopted < paired);
}

/// A proposal consensus pairs with the node's share is one step, also when
/// the share arrives first.
#[tokio::test]
async fn paired_proposal_is_one_step_when_the_share_arrives_first() {
    let (mut harness, _dir) = recorded_node(TIMEOUT_EPOCH_VERSION).await;
    let test_data = TestData::new_with_epoch_height(1, EPOCH_HEIGHT).await;
    let node_key = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let (proposal, share) = test_data.views[0].proposal_input_consensus(&node_key);

    harness.apply(share).await;
    harness.apply(proposal).await;
    assert!(
        harness
            .consensus
            .proposals()
            .live(ViewNumber::new(1))
            .is_some(),
        "setup: the node took the proposal"
    );

    let trace = harness.recorded();
    assert_eq!(trace_steps(&trace, "proposal"), 1);
    let events = events(&trace);
    assert!(
        events
            .iter()
            .any(|e| e["consensus"]["input"]["proposal"]["share"].is_object())
    );
}

/// The committee of the node's epoch is written, for a checker to tell
/// whether the node has a vote to cast there.
#[tokio::test]
async fn committee_of_the_nodes_epoch_is_written() {
    let trace = trace_of_a_proposal(TIMEOUT_EPOCH_VERSION).await;
    let node = BLSPubKey::generated_from_seed_indexed([0; 32], 0).0;
    let committee = trace
        .lines()
        .find_map(|l| l.strip_prefix("# committee 1 "))
        .expect("the committee of epoch 1 is written");
    let members: Vec<&str> = committee.split(' ').collect();
    assert_eq!(members.len(), 10);
    assert!(members.contains(&format!("\"{node}\"").as_str()));
}

/// The key of node 0 of the test network.
fn leader_key() -> BLSPubKey {
    BLSPubKey::generated_from_seed_indexed([0u8; 32], 0).0
}

/// `recorder` with one line written: the leader of view 1 in epoch 1.
fn with_a_line(mut recorder: Recorder) -> Recorder {
    recorder.leader::<TestTypes>(ViewNumber::new(1), EpochNumber::new(1), Some(&leader_key()));
    recorder
}

/// The line [`with_a_line`] writes.
fn the_line() -> String {
    format!(
        "# leader {} {} \"{}\"",
        ViewNumber::new(1),
        EpochNumber::new(1),
        leader_key()
    )
}

/// The files in `dir`, sorted.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("the directory exists")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    files.sort();
    files
}

/// The name and the text of the one file in `dir`.
fn only_file_in(dir: &Path) -> (String, String) {
    let files = files_in(dir);
    assert_eq!(files.len(), 1, "one file in {}: {files:?}", dir.display());
    let name = files[0]
        .file_name()
        .and_then(|name| name.to_str())
        .expect("a file name in UTF-8")
        .to_string();
    let text = std::fs::read_to_string(&files[0]).expect("the trace is readable");
    (name, text)
}

/// A recorder for a directory creates it with its missing parents, and
/// writes one file there named by its label, `::` written as `-`, and a
/// sequence number.
#[test]
fn recorder_in_a_directory_writes_one_file_named_by_its_label() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("missing").join("parents");
    let recorder = Recorder::in_dir(&dir, "tests::trace_recorder::label").unwrap();
    assert!(recorder.recording());
    drop(with_a_line(recorder));

    let (name, text) = only_file_in(&dir);
    let seq = name
        .strip_prefix("tests-trace_recorder-label.")
        .and_then(|rest| rest.strip_suffix(".jsonl"))
        .unwrap_or_else(|| panic!("{name} is not named <label>.<n>.jsonl"));
    assert!(
        !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()),
        "{name}: the sequence number is not decimal"
    );
    assert!(text.lines().any(|l| l == the_line()), "{text}");
}

/// A recorder for a directory that wrote no line writes no file.
#[test]
fn recorder_in_a_directory_that_wrote_nothing_writes_no_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("traces");
    let recorder = Recorder::in_dir(&dir, "label").unwrap();
    assert!(dir.is_dir(), "the directory is created");
    drop(recorder);
    assert_eq!(files_in(&dir), Vec::<PathBuf>::new());
}

/// A directory below a regular file cannot be created.
#[test]
fn recorder_in_a_directory_below_a_file_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, "").unwrap();
    assert!(Recorder::in_dir(&file.join("traces"), "label").is_err());
}

/// A run finished as failed is written with the failure note as its last
/// line, and nothing is written after it.
#[test]
fn finished_failed_run_ends_with_the_failure_note() {
    let tmp = tempfile::tempdir().unwrap();
    let recorder = with_a_line(Recorder::in_dir(tmp.path(), "label").unwrap());
    recorder.finish(Outcome::Failed).unwrap();

    let (_, text) = only_file_in(tmp.path());
    assert!(text.lines().any(|l| l == the_line()), "{text}");
    assert_eq!(text.lines().last(), Some("# test failed"), "{text}");
}

/// A run finished as passed has no failure note.
#[test]
fn finished_passed_run_has_no_failure_note() {
    let tmp = tempfile::tempdir().unwrap();
    let recorder = with_a_line(Recorder::in_dir(tmp.path(), "label").unwrap());
    recorder.finish(Outcome::Passed).unwrap();

    let (_, text) = only_file_in(tmp.path());
    assert!(text.lines().any(|l| l == the_line()), "{text}");
    assert!(!text.lines().any(|l| l == "# test failed"), "{text}");
}

/// A run finished as passed is written as the recorder would write it on
/// drop.
#[test]
fn finished_passed_run_is_the_trace_drop_writes() {
    let dropped = tempfile::tempdir().unwrap();
    let finished = tempfile::tempdir().unwrap();
    drop(with_a_line(
        Recorder::in_dir(dropped.path(), "label").unwrap(),
    ));
    with_a_line(Recorder::in_dir(finished.path(), "label").unwrap())
        .finish(Outcome::Passed)
        .unwrap();

    assert_eq!(
        only_file_in(finished.path()).1,
        only_file_in(dropped.path()).1
    );
}

/// An inert recorder has nothing to write, and finishes either way.
#[test]
fn inert_recorder_finishes_without_writing() {
    Recorder::writing_to(None).finish(Outcome::Passed).unwrap();
    Recorder::writing_to(None).finish(Outcome::Failed).unwrap();
}
