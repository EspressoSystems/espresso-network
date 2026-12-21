//! The traces the network runner writes of a run.
//!
//! With a trace directory set, every node of the run writes its trace there:
//! one per start of the node, named by the test, the node and the start. A
//! trace names its node by one key throughout, so a checker reads a dual-key
//! node as one node on both sides of the key switch.

use std::{collections::BTreeMap, panic::AssertUnwindSafe, path::Path, time::Duration};

use hotshot_example_types::node_types::TestTypesDualKey;
use serde_json::Value;

use crate::tests::common::{
    runner::{NetworkRunner, NodeAction, NodeChange, TestRunner},
    views,
};

const NUM_NODES: usize = 5;
const EPOCH_HEIGHT: u64 = 10;
const MAX_RUNTIME: Duration = Duration::from_secs(300);

/// The line a trace of a failed run has.
const TEST_FAILED: &str = "# test failed";

/// Every node of a run writes a trace of its first start, named by the test,
/// the node and the start. Each node is in every committee its trace lists,
/// and a run that passed is not noted as failed.
#[tokio::test(flavor = "multi_thread")]
async fn every_node_writes_a_trace_named_by_the_test() {
    let tmp = tempfile::tempdir().unwrap();
    TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(5)
        .max_runtime(MAX_RUNTIME)
        .trace_dir(tmp.path())
        .build()
        .run()
        .await
        .unwrap();

    let label = test_label();
    assert!(
        label.ends_with("-every_node_writes_a_trace_named_by_the_test"),
        "setup: the test thread is named after the test: {label}"
    );
    let traces = traces_in(tmp.path());
    for node in 0..NUM_NODES {
        let trace = trace_of(&traces, &label, node, 0);
        assert_in_its_committees(node, trace);
        assert!(
            !trace.lines().any(|l| l == TEST_FAILED),
            "node {node}'s trace of a run that passed says the test failed"
        );
    }
}

/// Every node of a dual-key network that crosses the key switch writes a
/// trace that names it by its BLS key throughout: no trace has an SLH-DSA
/// key, and each node is in its committees on both sides of the switch.
#[tokio::test(flavor = "multi_thread")]
async fn dual_key_nodes_keep_their_bls_names_across_the_key_switch() {
    /// Epochs 1 and 2 are BLS; epoch 3 starts at block 21.
    const SWITCH_EPOCH: u64 = 3;
    /// Block 25, in epoch 3.
    const TARGET_DECISIONS: usize = 25;
    let tmp = tempfile::tempdir().unwrap();
    NetworkRunner::<TestTypesDualKey>::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .key_switch_epoch(SWITCH_EPOCH)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .trace_dir(tmp.path())
        .build()
        .run()
        .await
        .unwrap();

    let label = test_label();
    let traces = traces_in(tmp.path());
    for node in 0..NUM_NODES {
        assert_in_its_committees(node, trace_of(&traces, &label, node, 0));
    }
    assert!(
        traces
            .values()
            .flat_map(|trace| committees(trace))
            .any(|(epoch, _)| epoch >= SWITCH_EPOCH),
        "no trace lists the members of a committee of epoch {SWITCH_EPOCH} or later"
    );
    for (name, trace) in &traces {
        assert!(!trace.contains("SLH_DSA"), "{name} has an SLH-DSA key");
    }
}

/// A node restarted with its storage writes a second trace, of its second
/// start, which says the node resumed as after a restart. The trace of its
/// first start does not.
#[tokio::test(flavor = "multi_thread")]
async fn node_restarted_with_its_storage_writes_a_trace_marked_as_restarted() {
    /// Leads view 4, and next leads view 9.
    const RESTARTING_NODE: usize = 4;
    const RESTART_VIEW: u64 = 4;
    let tmp = tempfile::tempdir().unwrap();
    TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(10)
        .max_runtime(MAX_RUNTIME)
        .persistent_storage(true)
        .tolerated_failed_views(views(RESTART_VIEW..=RESTART_VIEW + 10))
        .node_changes(vec![(
            RESTART_VIEW,
            vec![NodeChange {
                idx: RESTARTING_NODE,
                action: NodeAction::Restart,
            }],
        )])
        .trace_dir(tmp.path())
        .build()
        .run()
        .await
        .unwrap();

    let label = test_label();
    let traces = traces_in(tmp.path());
    let restarted = |trace: &str| trace.lines().any(|l| l.starts_with("# placed restart"));
    assert!(
        !restarted(trace_of(&traces, &label, RESTARTING_NODE, 0)),
        "the trace of the node's first start says it restarted"
    );
    assert!(
        restarted(trace_of(&traces, &label, RESTARTING_NODE, 1)),
        "the trace of the node's second start does not say it restarted"
    );
}

/// A run that does not reach its target in time fails, and every trace of it
/// says the test failed.
#[tokio::test(flavor = "multi_thread")]
async fn failed_run_has_the_failure_noted_in_every_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let result = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .target_decisions(1_000)
        .max_runtime(Duration::from_secs(5))
        .trace_dir(tmp.path())
        .build()
        .run()
        .await;
    assert!(
        result.is_err(),
        "setup: the run cannot reach its target in time"
    );

    let label = test_label();
    let traces = traces_in(tmp.path());
    for node in 0..NUM_NODES {
        trace_of(&traces, &label, node, 0);
    }
    for (name, trace) in &traces {
        assert!(
            trace.lines().any(|l| l == TEST_FAILED),
            "{name} does not say the test failed"
        );
    }
}

/// A test that fails after its run passed has the failure noted in every
/// trace of the run: a check after `run()` is part of the test, and a checker
/// leaves the runs of a failed test out.
#[tokio::test(flavor = "multi_thread")]
async fn test_failing_after_its_run_has_the_failure_noted_in_every_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let mut runner = TestRunner::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(5)
        .max_runtime(MAX_RUNTIME)
        .trace_dir(tmp.path())
        .build();
    runner.run().await.unwrap();
    // A check after the run fails while the test still holds the runner.
    let unwound = std::panic::catch_unwind(AssertUnwindSafe(move || {
        let _runner = runner;
        panic!("a check after the run fails");
    }));
    assert!(unwound.is_err(), "setup: the check after the run fails");

    let label = test_label();
    let traces = traces_in(tmp.path());
    for node in 0..NUM_NODES {
        trace_of(&traces, &label, node, 0);
    }
    for (name, trace) in &traces {
        assert!(
            trace.lines().any(|l| l == TEST_FAILED),
            "{name} does not say the test failed"
        );
    }
}

/// The label the runner names the traces of the running test by: the name of
/// the test's thread, with `::` written as `-`.
fn test_label() -> String {
    std::thread::current()
        .name()
        .expect("a test runs on a thread named after it")
        .replace("::", "-")
}

/// The text of each file in `dir`, by file name.
fn traces_in(dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_dir(dir)
        .expect("the trace directory exists")
        .map(|entry| {
            let path = entry.expect("a directory entry").path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("a file name in UTF-8")
                .to_string();
            let text = std::fs::read_to_string(&path).expect("a trace is readable");
            (name, text)
        })
        .collect()
}

/// The one trace of start `generation` of node `node`, named
/// `<label>-node<node>-gen<generation>.<n>.jsonl`.
fn trace_of<'a>(
    traces: &'a BTreeMap<String, String>,
    label: &str,
    node: usize,
    generation: u64,
) -> &'a str {
    let prefix = format!("{label}-node{node}-gen{generation}.");
    let found: Vec<&str> = traces
        .iter()
        .filter(|(name, _)| {
            name.strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".jsonl"))
                .is_some_and(|seq| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|(_, trace)| trace.as_str())
        .collect();
    assert_eq!(
        found.len(),
        1,
        "node {node} writes one trace of start {generation}, named {prefix}<n>.jsonl; the files \
         are {:?}",
        traces.keys()
    );
    found[0]
}

/// The node the identity line of `trace`, its first line, names, quoted as
/// the trace writes a key.
fn identity(trace: &str) -> String {
    let line = trace.lines().next().expect("a trace has a line");
    let fields = line
        .strip_prefix("# trace ")
        .unwrap_or_else(|| panic!("the first line is not the identity line: {line}"));
    let fields: Value = serde_json::from_str(fields).expect("the identity line's fields are JSON");
    let node = fields["node"]
        .as_str()
        .expect("the identity line names the node");
    format!("\"{node}\"")
}

/// The committees `trace` lists members of, each as its epoch and members.
fn committees(trace: &str) -> Vec<(u64, Vec<&str>)> {
    trace
        .lines()
        .filter_map(|l| l.strip_prefix("# committee "))
        .filter_map(|rest| {
            let mut words = rest.split(' ').filter(|word| !word.is_empty());
            let epoch = words
                .next()
                .expect("a committee line names its epoch")
                .parse()
                .expect("an epoch is a number");
            let members: Vec<&str> = words.collect();
            (!members.is_empty()).then_some((epoch, members))
        })
        .collect()
}

/// The node of `trace` is in every committee the trace lists members of, and
/// there is one.
fn assert_in_its_committees(node: usize, trace: &str) {
    let name = identity(trace);
    let committees = committees(trace);
    assert!(
        !committees.is_empty(),
        "node {node}'s trace lists no committee"
    );
    for (epoch, members) in committees {
        assert!(
            members.contains(&name.as_str()),
            "node {node}, named {name}, is not in its committee of epoch {epoch}: {members:?}"
        );
    }
}
