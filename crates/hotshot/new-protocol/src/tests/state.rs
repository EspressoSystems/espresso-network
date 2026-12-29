use std::sync::Arc;

use committable::{Commitment, Committable};
use hotshot_example_types::{
    block_types::{TestBlockPayload, TestMetadata},
    node_types::{TEST_VERSIONS, TestTypes},
    state_types::{INVALID_BLOCK_NUMBER, TestInstanceState, TestStateDelta, TestValidatedState},
};
use hotshot_types::{
    data::{Leaf2, VidCommitment, ViewNumber, vid_commitment},
    traits::{
        BlockPayload, EncodeBytes, ValidatedState,
        block_contents::{BlockHeader, BuilderFee},
        signature_key::BuilderSignatureKey,
    },
    vote::{Certificate, HasViewNumber},
};

use crate::{
    helpers::{proposal_commitment, test_upgrade_lock},
    message::Proposal,
    state::{HeaderRequest, StateManager, StateManagerOutput, StateRequest, UpdateLeaf},
    tests::common::utils::{TestData, TestView},
};

/// Build a StateRequest from a TestView.
fn make_state_request(view: &TestView) -> StateRequest<TestTypes> {
    let proposal: Proposal<TestTypes> = view.proposal.data.clone();
    StateRequest {
        view: view.view_number,
        parent_view: proposal.justify_qc.view_number(),
        epoch: view.epoch_number,
        block: BlockHeader::<TestTypes>::block_number(&proposal.block_header).into(),
        proposal: proposal.clone(),
        parent_commitment: proposal.justify_qc.data().leaf_commit,
        payload_size: None,
    }
}

/// Move `request` onto the leaf `parent`, binding its header as that leaf's child would.
fn extend_parent(request: &mut StateRequest<TestTypes>, parent: Commitment<Leaf2<TestTypes>>) {
    request.parent_commitment = parent;
    request.proposal.block_header.parent_leaf_commitment = parent.into();
}

/// Build a HeaderRequest from a TestView (as the parent).
fn make_header_request(
    parent_view: &TestView,
    target_view: ViewNumber,
) -> HeaderRequest<TestTypes> {
    let parent_proposal: Proposal<TestTypes> = parent_view.proposal.data.clone();
    let block = TestBlockPayload::genesis();
    let metadata = TestMetadata {
        num_transactions: 0,
    };
    let VidCommitment::V2(payload_commitment) = vid_commitment(
        &block.encode(),
        &metadata.encode(),
        10,
        TEST_VERSIONS.test.base,
    ) else {
        panic!("the new protocol commits with AvidmGf2");
    };
    let builder_commitment =
        <TestBlockPayload as BlockPayload<TestTypes>>::builder_commitment(&block, &metadata);
    let (builder_key, builder_private_key) =
        <hotshot_types::signature_key::BuilderKey as BuilderSignatureKey>::generated_from_seed_indexed([0; 32], 0);
    let builder_signature =
        <hotshot_types::signature_key::BuilderKey as BuilderSignatureKey>::sign_builder_message(
            &builder_private_key,
            &[0u8],
        )
        .unwrap();
    HeaderRequest {
        view: target_view,
        epoch: parent_view.epoch_number,
        parent_proposal: parent_proposal.clone(),
        payload_commitment,
        builder_commitment,
        metadata,
        builder_fee: BuilderFee {
            fee_amount: 0,
            fee_account: builder_key,
            fee_signature: builder_signature,
        },
    }
}

async fn new_manager() -> StateManager<TestTypes> {
    let mut manager =
        StateManager::new(Arc::new(TestInstanceState::default()), test_upgrade_lock());
    let genesis_state = TestValidatedState::default();
    // Must match the version used by `TestViewGenerator` (which produces the
    // proposals fed to the manager), otherwise the genesis leaf commitment
    // won't match the `parent_commitment` carried by the first proposal's
    // justify_qc.
    let genesis_leaf = Leaf2::<TestTypes>::genesis(
        &genesis_state,
        &TestInstanceState::default(),
        TEST_VERSIONS.vid2.base,
    )
    .await;
    manager.seed_state(ViewNumber::genesis(), Arc::new(genesis_state), genesis_leaf);
    manager
}

fn count_state_verified(events: &[StateManagerOutput<TestTypes>]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e,
                StateManagerOutput::State {
                    validated: true,
                    ..
                }
            )
        })
        .count()
}

fn count_header_created(events: &[StateManagerOutput<TestTypes>]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e,
                StateManagerOutput::Header {
                    header: Some(_),
                    ..
                }
            )
        })
        .count()
}

/// A child whose parent state is missing is queued, with no stub and no output.
#[tokio::test]
async fn test_state_request_missing_parent_spawns_nothing() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[1]));

    assert!(!manager.validated_contains_view(test_data.views[1].view_number));
    assert!(manager.next().await.is_none(), "no work may be spawned");
}

/// Children and descendants queued on a missing parent validate once it validates.
#[tokio::test]
async fn test_state_request_late_parent_validates_descendants() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;

    manager.request_state(make_state_request(&test_data.views[2]));
    manager.request_state(make_state_request(&test_data.views[1]));
    for view in &test_data.views[1..3] {
        assert!(!manager.validated_contains_view(view.view_number));
    }
    manager.request_state(make_state_request(&test_data.views[0]));

    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(count_state_verified(&outputs), 3);
    assert_eq!(outputs.len(), 3);
}

/// A leader header request queued on a missing parent runs once the parent validates.
#[tokio::test]
async fn test_header_request_after_missing_parent_validates() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;

    manager.request_state(make_state_request(&test_data.views[1]));
    manager.request_header(make_header_request(
        &test_data.views[1],
        test_data.views[2].view_number,
    ));
    assert!(!manager.validated_contains_view(test_data.views[1].view_number));
    manager.request_state(make_state_request(&test_data.views[0]));

    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(count_state_verified(&outputs), 2);
    assert_eq!(count_header_created(&outputs), 1);
}

fn leaf_update(view: &TestView, delta: bool) -> UpdateLeaf<TestTypes> {
    let proposal: Proposal<TestTypes> = view.proposal.data.clone();
    UpdateLeaf {
        view: view.view_number,
        state: Arc::new(
            <TestValidatedState as ValidatedState<TestTypes>>::from_header(&proposal.block_header),
        ),
        delta: delta.then(|| Arc::new(TestStateDelta {})),
        leaf: proposal.into(),
    }
}

/// A delta-less update neither aborts an in-flight validation nor releases queued work.
#[tokio::test]
async fn test_update_state_without_delta_keeps_in_flight_validation() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[0]));
    manager.request_state(make_state_request(&test_data.views[1]));
    manager.update_state(leaf_update(&test_data.views[0], false));

    assert!(!manager.validated_contains_view(test_data.views[0].view_number));

    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(count_state_verified(&outputs), 2);
}

/// A delta-less update for an existing stub keeps the stub and starts nothing.
#[tokio::test]
async fn test_update_state_without_delta_existing_stub() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.seed_from_header(test_data.views[0].proposal.data.clone());
    let update = leaf_update(&test_data.views[0], false);
    let state = update.state.clone();
    manager.update_state(update);

    let entry = manager.get_state(test_data.views[0].view_number).unwrap();
    assert!(entry.delta.is_none());
    assert!(Arc::ptr_eq(&entry.state, &state), "stub state is replaced");
    assert!(manager.next().await.is_none());
}

/// A delta-less update for an unknown leaf inserts nothing and releases nothing.
#[tokio::test]
async fn test_update_state_without_delta_missing_entry() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[1]));
    manager.update_state(leaf_update(&test_data.views[0], false));

    assert!(!manager.validated_contains_view(test_data.views[0].view_number));
    assert!(manager.next().await.is_none());

    manager.request_state(make_state_request(&test_data.views[0]));
    manager.next().await.expect("parent validates");
    manager.next().await.expect("queued request survived");
    assert!(manager.validated_contains_view(test_data.views[1].view_number));
}

/// `seed_decided` runs work queued on the decided leaf.
#[tokio::test]
async fn test_seed_decided_releases_queued_work() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[1]));
    manager.request_header(make_header_request(
        &test_data.views[1],
        test_data.views[2].view_number,
    ));
    manager.seed_decided(test_data.views[0].leaf.clone());

    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(count_state_verified(&outputs), 1);
    assert_eq!(count_header_created(&outputs), 1);
}

/// `seed_decided` does not abort a validation in flight.
#[tokio::test]
async fn test_seed_decided_in_flight_is_noop() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[0]));
    manager.seed_decided(test_data.views[0].leaf.clone());

    assert!(!manager.validated_contains_view(test_data.views[0].view_number));
    manager.next().await.expect("validation was not aborted");
    let entry = manager.get_state(test_data.views[0].view_number).unwrap();
    assert!(entry.delta.is_some());
}

/// `seed_decided` does not displace a validated state.
#[tokio::test]
async fn test_seed_decided_validated_is_noop() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[0]));
    manager.next().await.expect("validation completes");
    manager.seed_decided(test_data.views[0].leaf.clone());

    let entry = manager.get_state(test_data.views[0].view_number).unwrap();
    assert!(entry.delta.is_some());
    assert!(manager.next().await.is_none());
}

/// Seeding the same leaf twice leaves one stub and starts nothing.
#[tokio::test]
async fn test_seed_decided_twice_is_noop() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.seed_decided(test_data.views[1].leaf.clone());
    manager.seed_decided(test_data.views[1].leaf.clone());

    assert!(manager.validated_contains_view(test_data.views[1].view_number));
    assert!(manager.next().await.is_none());
}

/// View 1's proposal with a header that fails validation, and queued work on it:
/// view 2's validation and the header for view 3.
fn invalid_leaf_with_queued_work(
    manager: &mut StateManager<TestTypes>,
    test_data: &TestData,
) -> (StateRequest<TestTypes>, Leaf2<TestTypes>) {
    let mut bad: Proposal<TestTypes> = test_data.views[0].proposal.data.clone();
    bad.block_header.block_number = INVALID_BLOCK_NUMBER;

    let mut bad_request = make_state_request(&test_data.views[0]);
    bad_request.proposal = bad.clone();
    let mut child = make_state_request(&test_data.views[1]);
    extend_parent(&mut child, proposal_commitment(&bad));
    let mut header = make_header_request(&test_data.views[0], test_data.views[2].view_number);
    header.parent_proposal = bad.clone();

    manager.request_state(bad_request.clone());
    manager.request_state(child);
    manager.request_header(header);
    (bad_request, bad.into())
}

/// A failed validation keeps the work queued on it.
#[tokio::test]
async fn test_state_failure_keeps_queue() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;
    let (_, bad_leaf) = invalid_leaf_with_queued_work(&mut manager, &test_data);

    let output = manager.next().await.expect("failure is reported");
    assert!(matches!(
        output,
        StateManagerOutput::State {
            validated: false,
            ..
        }
    ));
    assert!(manager.next().await.is_none(), "queued work must not run");

    manager.seed_decided(bad_leaf);
    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(count_state_verified(&outputs), 1);
    assert_eq!(count_header_created(&outputs), 1);
}

/// A decided leaf whose validation fails after `seed_decided` skipped it is
/// reseeded, releasing the work queued on it.
#[tokio::test]
async fn test_seed_decided_reseeds_after_validation_failure() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;
    let (_, bad_leaf) = invalid_leaf_with_queued_work(&mut manager, &test_data);

    manager.seed_decided(bad_leaf);

    let first = manager.next().await.expect("failure is reported");
    assert!(matches!(
        first,
        StateManagerOutput::State {
            validated: false,
            ..
        }
    ));
    let mut outputs = vec![first];
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(outputs.len(), 3);
    assert_eq!(count_state_verified(&outputs), 1);
    assert_eq!(count_header_created(&outputs), 1);
}

/// A stub seeded from a header while the leaf validates releases the queued work
/// when that validation fails.
#[tokio::test]
async fn test_seed_from_header_during_failed_validation_releases_queue() {
    assert_stub_releases_queue_on_failure(false).await;
}

/// Same, with the leaf also decided while it validates.
#[tokio::test]
async fn test_seed_from_header_and_decide_during_failed_validation_releases_queue() {
    assert_stub_releases_queue_on_failure(true).await;
}

async fn assert_stub_releases_queue_on_failure(decide: bool) {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;
    let (bad_request, bad_leaf) = invalid_leaf_with_queued_work(&mut manager, &test_data);

    manager.seed_from_header(bad_request.proposal);
    if decide {
        manager.seed_decided(bad_leaf);
    }

    let first = manager.next().await.expect("failure is reported");
    assert!(matches!(
        first,
        StateManagerOutput::State {
            validated: false,
            ..
        }
    ));
    let mut outputs = vec![first];
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(outputs.len(), 3);
    assert_eq!(count_state_verified(&outputs), 1);
    assert_eq!(count_header_created(&outputs), 1);
}

/// An older in-flight leaf does not displace a newer one, so the newer leaf's
/// failed validation still releases its queued work.
#[tokio::test]
async fn test_seed_decided_older_leaf_keeps_newer_in_flight() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;

    let mut bad: Proposal<TestTypes> = test_data.views[1].proposal.data.clone();
    bad.block_header.block_number = INVALID_BLOCK_NUMBER;
    let mut bad_request = make_state_request(&test_data.views[1]);
    bad_request.proposal = bad.clone();
    bad_request.parent_commitment = make_state_request(&test_data.views[0]).parent_commitment;
    let mut child = make_state_request(&test_data.views[2]);
    extend_parent(&mut child, proposal_commitment(&bad));
    let older = make_state_request(&test_data.views[0]);

    manager.request_state(bad_request);
    manager.request_state(child);
    manager.request_state(older);
    manager.seed_decided(bad.into());
    manager.seed_decided(test_data.views[0].leaf.clone());

    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(count_state_verified(&outputs), 2);
}

/// A header bound to a leaf other than its parent fails validation.
#[tokio::test]
async fn test_header_not_bound_to_its_parent_fails_validation() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(2).await;

    let mut request = make_state_request(&test_data.views[0]);
    let other_leaf = test_data.views[1].leaf.commit();
    request.proposal.block_header.parent_leaf_commitment = other_leaf.into();
    manager.request_state(request);

    let output = manager.next().await.expect("failure is reported");
    assert!(matches!(
        output,
        StateManagerOutput::State {
            validated: false,
            ..
        }
    ));
}

/// State request with seeded genesis parent spawns validation and produces output.
#[tokio::test]
async fn test_state_request_with_genesis_parent() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(2).await;

    manager.request_state(make_state_request(&test_data.views[0]));

    let output = manager.next().await.expect("should produce output");
    assert!(
        matches!(
            output,
            StateManagerOutput::State {
                validated: true,
                ..
            }
        ),
        "Should receive validated state output after validation completes"
    );
}

/// Sequential state requests: view 1 completes, then view 2 uses its result.
#[tokio::test]
async fn test_sequential_state_requests() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    // Request view 1 and let it complete.
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.next().await.expect("view 1 should complete");

    // Request view 2 — parent (view 1) should now exist.
    manager.request_state(make_state_request(&test_data.views[1]));
    let output = manager.next().await.expect("should produce output");
    assert!(
        matches!(
            output,
            StateManagerOutput::State {
                validated: true,
                ..
            }
        ),
        "View 2 should produce StateVerified"
    );
}

/// State request queued behind in-progress parent auto-starts when parent completes.
#[tokio::test]
async fn test_state_request_queued_behind_parent() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    // Send both requests before either completes.
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.request_state(make_state_request(&test_data.views[1]));

    // next() should process view 1, then eagerly chain view 2.
    let output1 = manager.next().await.expect("view 1 should complete");
    let output2 = manager.next().await.expect("view 2 should complete");
    assert_eq!(
        count_state_verified(&[output1, output2]),
        2,
        "Both views should complete after pending resolution"
    );
}

/// Header request with existing parent state produces header output.
#[tokio::test]
async fn test_header_request_with_parent() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    // Complete state for view 1 so it can be used as parent for header.
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.next().await.expect("view 1 should complete");

    // Now request a header with view 1 as parent.
    let header_req = make_header_request(&test_data.views[0], test_data.views[1].view_number);
    manager.request_header(header_req);

    let output = manager.next().await.expect("should produce output");
    assert!(
        matches!(
            output,
            StateManagerOutput::Header {
                header: Some(_),
                ..
            }
        ),
        "Should receive HeaderCreated after header creation completes"
    );
}

/// Header request queued behind in-progress state starts when state completes.
#[tokio::test]
async fn test_header_request_queued_behind_state() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    // Send state request for view 1 (starts validation).
    manager.request_state(make_state_request(&test_data.views[0]));

    // Send header request with view 1 as parent BEFORE view 1 completes.
    let header_req = make_header_request(&test_data.views[0], test_data.views[1].view_number);
    manager.request_header(header_req);

    // next() processes state completion, which chains the header request.
    let output1 = manager.next().await.expect("state should complete");
    assert!(
        matches!(
            output1,
            StateManagerOutput::State {
                validated: true,
                ..
            }
        ),
        "State should be verified first"
    );

    let output2 = manager.next().await.expect("header should complete");
    assert!(
        matches!(
            output2,
            StateManagerOutput::Header {
                header: Some(_),
                ..
            }
        ),
        "Header should be created after pending state resolves"
    );
}

/// Duplicate state request for the same view is ignored.
#[tokio::test]
async fn test_duplicate_state_request_ignored() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(2).await;

    // Send same state request twice.
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.request_state(make_state_request(&test_data.views[0]));

    let output = manager.next().await.expect("should produce output");
    assert!(matches!(
        output,
        StateManagerOutput::State {
            validated: true,
            ..
        }
    ));

    // No second output — duplicate was ignored.
    assert!(
        manager.next().await.is_none(),
        "Duplicate request should be ignored — only one response"
    );
}

/// Two header requests with the same parent but different views must both
/// run.  This is the common case after consecutive timeouts where the
/// `locked_cert` doesn't change: a leader for view N+1 and view N+2 both
/// build proposals against the same parent.
#[tokio::test]
async fn test_header_requests_same_parent_different_views() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;

    // Complete state for view 1 so it can be used as parent.
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.next().await.expect("view 1 should complete");

    // Two header requests sharing the same parent (view 1) but targeting
    // different views.  Both must produce headers; neither may be deduped.
    let req_a = make_header_request(&test_data.views[0], test_data.views[1].view_number);
    let req_b = make_header_request(&test_data.views[0], test_data.views[2].view_number);
    manager.request_header(req_a);
    manager.request_header(req_b);

    let mut outputs = Vec::new();
    for _ in 0..2 {
        outputs.push(manager.next().await.expect("should produce output"));
    }
    assert_eq!(
        count_header_created(&outputs),
        2,
        "Both header requests should complete — same parent, different views"
    );
}

/// State and header requests for different views can be interleaved.
#[tokio::test]
async fn test_interleaved_state_and_header_requests() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;

    // Start state validation for views 1 and 2, plus header request for view 2
    // (with view 1 as parent).
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.request_state(make_state_request(&test_data.views[1]));
    let header_req = make_header_request(&test_data.views[0], test_data.views[1].view_number);
    manager.request_header(header_req);

    // Collect all outputs.
    let mut outputs = Vec::new();
    for _ in 0..3 {
        outputs.push(manager.next().await.expect("should produce output"));
    }

    assert_eq!(
        count_state_verified(&outputs),
        2,
        "Both state requests should complete"
    );
    assert_eq!(
        count_header_created(&outputs),
        1,
        "Header request should complete"
    );
}

/// A decide that garbage-collects a still-running validation must not orphan
/// the requests queued behind it: view 2's own validation queued on view 1,
/// and the header for view 3 (led by this node) queued on view 2.
#[tokio::test]
async fn test_gc_releases_requests_queued_on_aborted_validation() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(4).await;

    // Spawned but not yet polled, so view 1 is still in flight at the gc.
    manager.request_state(make_state_request(&test_data.views[0]));
    manager.request_state(make_state_request(&test_data.views[1]));
    manager.request_header(make_header_request(
        &test_data.views[1],
        test_data.views[2].view_number,
    ));

    manager.gc(test_data.views[1].view_number);

    let mut outputs = Vec::new();
    while let Some(output) = manager.next().await {
        outputs.push(output);
    }
    assert_eq!(
        count_state_verified(&outputs),
        1,
        "view 2 should validate against a stub of the aborted view 1"
    );
    assert_eq!(
        count_header_created(&outputs),
        1,
        "the header for view 3 should be built once view 2's state lands"
    );
}

/// No stub is seeded for an aborted validation nothing is queued on.
#[tokio::test]
async fn test_gc_aborts_stale_validation_without_dependents() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(3).await;

    manager.request_state(make_state_request(&test_data.views[0]));
    manager.gc(test_data.views[1].view_number);

    assert!(
        manager.next().await.is_none(),
        "the aborted validation should produce no output"
    );
    assert!(
        !manager.validated_contains_view(test_data.views[0].view_number),
        "no stub should be seeded for a view nothing is queued on"
    );
}

/// gc keeps validated states up to 8 views below the decided view and drops stubs below it.
#[tokio::test]
async fn test_gc_retains_validated_states_within_margin() {
    let mut manager = new_manager().await;
    let test_data = TestData::new(20).await;
    let decided = &test_data.views[10];
    let at = |below: u64| test_data.views[10 - below as usize].view_number;

    manager.update_state(leaf_update(&test_data.views[10 - 8], true));
    manager.update_state(leaf_update(&test_data.views[10 - 9], true));
    manager.seed_from_header(test_data.views[9].proposal.data.clone());
    manager.gc(decided.view_number);

    assert!(manager.validated_contains_view(at(8)));
    assert!(!manager.validated_contains_view(at(9)));
    assert!(
        !manager.validated_contains_view(at(1)),
        "stubs are not retained"
    );
}
