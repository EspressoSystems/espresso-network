use std::{collections::BTreeMap, marker::PhantomData, net::Ipv4Addr, time::Duration};

use committable::Committable;
use hotshot_example_types::{
    node_types::{TEST_VERSIONS, TestTypes},
    state_types::TestInstanceState,
    storage_types::TestStorage,
};
use hotshot_metrics::NoMetrics;
use hotshot_types::{
    addr::NetAddr,
    consensus::ConsensusMetricsValue,
    data::{EpochNumber, Leaf2, QuorumProposalWrapper, ViewNumber},
    event::HotShotAction,
    initializer::HotShotInitializer,
    light_client::StateKeyPair,
    message::Proposal as SignedProposal,
    signature_key::BLSPubKey,
    signer::Signer,
    simple_vote::LockView,
    traits::{
        signature_key::{SchemeId, SignatureKey},
        storage::Storage as _,
    },
    upgrade_config::UpgradeConfig,
    x25519::Keypair,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use versions::{TIMEOUT_EPOCH_VERSION, Upgrade};

use crate::{
    consensus::{ConsensusInput, ConsensusOutput, PayloadMode},
    coordinator::{Coordinator, restored::Restored},
    helpers::{proposal_commitment, test_upgrade_lock},
    message::{Message, MessageType, Proposal, ProposalFetchMessage, Validated},
    network::Cliquenet,
    storage::Storage,
    tests::common::{
        assertions::{any, is_proposal_paired},
        harness::TestHarness,
        mock::MockCoordinator,
        runner::{NodeAction, NodeChange, TestRunner},
        utils::{TestData, TestView, build_timeout_cert, mock_membership_with_num_nodes},
        views,
    },
};

// ---------------------------------------------------------------------------
// Restart from blank state (with epochs)
// ---------------------------------------------------------------------------

/// 10 nodes, 1 restarts from blank state at view 11, epoch_height=10.
///
/// Verifies that a single node can restart from genesis while the rest of
/// the network continues, and that it catches up and participates across
/// epoch boundaries.
#[tokio::test(flavor = "multi_thread")]
async fn restart_one_node_with_epochs() {
    TestRunner::builder()
        .num_nodes(10)
        .target_decisions(30)
        .epoch_height(10)
        .node_changes(vec![(
            11,
            vec![NodeChange {
                idx: 5,
                action: NodeAction::Restart,
            }],
        )])
        .build()
        .run()
        .await
        .unwrap();
}

/// 10 nodes, f=3 restart from blank state simultaneously at view 15,
/// epoch_height=10.
///
/// Verifies the network recovers when the maximum tolerable number of
/// nodes restart at once.  Views where a restarting node is leader during
/// catchup are expected to fail.
#[tokio::test(flavor = "multi_thread")]
async fn restart_f_nodes_with_epochs() {
    // Nodes 7, 8, 9 restart at view 13.  Their first leader views after
    // restart are 17(7), 18(8), 19(9) — they should propose while catching
    // up.  Views 27(7), 28(8), 29(9) are in the epoch transition zone and
    // may also fail if the DRB hasn't arrived yet, but this tests that it does.
    TestRunner::builder()
        .num_nodes(10)
        .target_decisions(30)
        .epoch_height(10)
        .node_changes(vec![(
            11,
            vec![
                NodeChange {
                    idx: 7,
                    action: NodeAction::Restart,
                },
                NodeChange {
                    idx: 8,
                    action: NodeAction::Restart,
                },
                NodeChange {
                    idx: 9,
                    action: NodeAction::Restart,
                },
            ],
        )])
        .build()
        .run()
        .await
        .unwrap();
}

/// 5 nodes all crash at view ~5 and restart with their persisted storage.
///
/// Each node resumes from its persisted decided anchor (the newest decided
/// leaf at crash time) instead of re-growing the chain from genesis, and
/// the persisted action records keep every node out of the views it acted
/// in before the crash: views resume past the crash and no node records a
/// Vote or Propose action twice for any view.
/// The crash/recovery window is nondeterministic, so those views are
/// excluded from the usual per-view verification.
#[tokio::test(flavor = "multi_thread")]
async fn restart_all_nodes_with_storage() {
    let num_nodes = 5;
    let crash_view = 5;
    let mut runner = TestRunner::builder()
        .num_nodes(num_nodes)
        .target_decisions(35)
        .epoch_height(10)
        .persistent_storage(true)
        .tolerated_failed_views(views(1..=30))
        .node_changes(vec![(
            crash_view,
            (0..num_nodes)
                .map(|idx| NodeChange {
                    idx,
                    action: NodeAction::Restart,
                })
                .collect(),
        )])
        .build();
    runner.run().await.unwrap();

    for (idx, storage) in runner.node_storages().iter().enumerate() {
        assert_no_view_reentered(idx, storage).await;

        let (anchor, _) = storage
            .anchor_leaf()
            .await
            .unwrap_or_else(|| panic!("node {idx} has no persisted anchor"));
        assert!(
            *anchor.view_number() > crash_view,
            "node {idx} anchor stuck at view {} — it did not keep deciding after the restart",
            anchor.view_number()
        );
    }
}

/// All nodes crash at the epoch boundary and restart with storage: the quorum
/// must re-cast its phase-2 votes (without re-recording any action) or the
/// epoch transition never completes.
#[tokio::test(flavor = "multi_thread")]
async fn restart_all_nodes_at_epoch_boundary() {
    let num_nodes = 5;
    let crash_view = 10;
    let mut runner = TestRunner::builder()
        .num_nodes(num_nodes)
        .target_decisions(35)
        .epoch_height(10)
        .persistent_storage(true)
        .tolerated_failed_views(views(1..=30))
        .node_changes(vec![(
            crash_view,
            (0..num_nodes)
                .map(|idx| NodeChange {
                    idx,
                    action: NodeAction::Restart,
                })
                .collect(),
        )])
        .build();
    runner.run().await.unwrap();

    for (idx, storage) in runner.node_storages().iter().enumerate() {
        assert_no_view_reentered(idx, storage).await;

        let (anchor, _) = storage
            .anchor_leaf()
            .await
            .unwrap_or_else(|| panic!("node {idx} has no persisted anchor"));
        assert!(
            *anchor.view_number() > crash_view,
            "node {idx} anchor stuck at view {} — it did not keep deciding past the epoch \
             boundary after the restart",
            anchor.view_number()
        );
    }
}

// ---------------------------------------------------------------------------
// View divergence between cohorts
// ---------------------------------------------------------------------------

/// Reproduces a devnet stall after a mass restart. 4 of 6 nodes (2/3 of
/// stake — one short of the 2f+1 = 5 timeout-cert threshold) sit on view 1,
/// while nodes 4 and 5 (1/3 of stake — one short of the f+1 = 3 one-honest
/// threshold) advanced to view 3 via timeout certificates the majority never
/// received, e.g. formed while it was down.
///
/// Without catchup this deadlocks permanently: the majority's view-1 timeout
/// votes are stale to the minority (dropped on receipt), so it only ever
/// re-forms a one-honest cert for view 1, while the minority cannot reach
/// any threshold at view 3 — no certificate forms on any single view. The
/// stale-vote catchup reply and the TC attached to timeout votes let the
/// majority adopt view 3; the pooled timeout votes then form a full timeout
/// certificate and views progress normally.
#[tokio::test(flavor = "multi_thread")]
async fn view_divergence_between_cohorts_recovers() {
    let num_nodes = 6;
    let epoch_height = 100;
    let (public_key, private_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
    let (membership, _storage, _client) =
        mock_membership_with_num_nodes(num_nodes, epoch_height, public_key);
    let epoch_membership = membership
        .membership_for_epoch(EpochNumber::genesis())
        .unwrap();
    let ahead: Vec<_> = [1, 2]
        .map(|view| {
            build_timeout_cert(
                ViewNumber::new(view),
                EpochNumber::genesis(),
                &epoch_membership,
                &private_key,
            )
        })
        .into_iter()
        .collect();

    TestRunner::builder()
        .num_nodes(num_nodes)
        .target_decisions(10)
        .epoch_height(epoch_height)
        .initial_timeout_certs(BTreeMap::from([(4, ahead.clone()), (5, ahead)]))
        .tolerated_failed_views(views(1..=3))
        .build()
        .run()
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Late start (with epochs)
// ---------------------------------------------------------------------------

/// 10 nodes, 1 starts late at view 20, epoch_height=10.
///
/// Node 9 is initially offline.  At view 20 (after 2 epoch transitions)
/// it joins the network from genesis and must catch up.  Views where
/// node 9 was leader while offline are expected to fail.
#[tokio::test(flavor = "multi_thread")]
async fn late_start_one_node_with_epochs() {
    // Node 9 is leader for 9, 19, 29, 39.  It rejoins right after
    // it would have led for view 39 and should propose at view 49 in epoch 3
    TestRunner::builder()
        .num_nodes(10)
        .target_decisions(50)
        .max_runtime(Duration::from_secs(500))
        .epoch_height(15)
        .expected_failed_views(views([9, 19, 29, 39]))
        .node_changes(vec![(
            39,
            vec![NodeChange {
                idx: 9,
                action: NodeAction::Start,
            }],
        )])
        .build()
        .run()
        .await
        .unwrap();
}

/// 10 nodes, 1 starts late at view 39, epoch_height=15, at the version whose
/// timeout votes and certificates bind their epoch.
///
/// The 0.7 twin of `late_start_one_node_with_epochs`. The views node 9 would
/// have led while offline time out, so the nine live nodes leave them on epoch
/// binding certificates, across two epoch boundaries.
///
/// Node 9 itself catches up on a high QC rather than on one of those
/// certificates: it joins once view 39 has decided, and `catchup_evidence`
/// offers whichever of the locked QC and the newest timeout certificate has
/// the higher view, which by then is the QC.
#[tokio::test(flavor = "multi_thread")]
async fn late_start_one_node_with_epochs_bound() {
    TestRunner::builder()
        .num_nodes(10)
        .target_decisions(50)
        .max_runtime(Duration::from_secs(500))
        .epoch_height(15)
        .expected_failed_views(views([9, 19, 29, 39]))
        .node_changes(vec![(
            39,
            vec![NodeChange {
                idx: 9,
                action: NodeAction::Start,
            }],
        )])
        .upgrade(Upgrade::trivial(TIMEOUT_EPOCH_VERSION))
        .build()
        .run()
        .await
        .unwrap();
}

/// 10 nodes, f=3 start late at view 20, epoch_height=10.
///
/// Nodes 7-9 are initially offline (the network runs with 7 nodes, the
/// minimum quorum for n=10).  At view 23 they all join simultaneously.
#[tokio::test(flavor = "multi_thread")]
async fn late_start_f_nodes_with_epochs() {
    TestRunner::builder()
        .num_nodes(10)
        .target_decisions(50)
        .max_runtime(Duration::from_secs(500))
        .epoch_height(15)
        .expected_failed_views(views([7, 8, 9, 17, 18, 19, 27, 28, 29, 37, 38, 39]))
        .node_changes(vec![
            (
                37,
                vec![
                    NodeChange {
                        idx: 7,
                        action: NodeAction::Start,
                    },
                    NodeChange {
                        idx: 8,
                        action: NodeAction::Start,
                    },
                ],
            ),
            (
                39,
                vec![NodeChange {
                    idx: 9,
                    action: NodeAction::Start,
                }],
            ),
        ])
        .build()
        .run()
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// The view a restarted node starts in
// ---------------------------------------------------------------------------

/// A restarted node starts in the view consensus is in.
///
/// The view timer runs for the view of the first `ViewChanged`, and consensus
/// answers a timeout only for a view it has reached.
#[tokio::test]
async fn restarted_node_starts_in_the_view_consensus_is_in() {
    let node_index = 0;
    let node = TestHarness::new(node_index).await;
    let mut restarted = restart(node, node_index).await;
    restarted.start();

    let started: Vec<ViewNumber> = restarted
        .outbox()
        .iter()
        .filter_map(|output| match output {
            ConsensusOutput::ViewChanged(view, _) => Some(*view),
            _ => None,
        })
        .collect();
    assert_eq!(started, [restarted.current_view()]);
    assert_eq!(restarted.current_view(), ViewNumber::new(1));
}

// ---------------------------------------------------------------------------
// Serving persisted proposals after a restart
// ---------------------------------------------------------------------------

/// A node that restarts answers a fetch for a proposal it persisted before
/// with the leader's signature, so the peer fetching it accepts it.
///
/// Fetch requests are broadcast, so this copy is the only answer once every
/// node holding the proposal has restarted.
#[tokio::test]
async fn restarted_node_serves_a_persisted_proposal_a_peer_accepts() {
    let test_data = TestData::new(1).await;
    let view = &test_data.views[0];
    let node_index = 0;

    let mut node = TestHarness::new(node_index).await;
    let node_key = node.connect_info().0;
    for fragment in view.vid_share_inputs(&node_key) {
        node.message(fragment);
    }
    node.message(view.proposal_input());
    node.process_until_output(|outputs| any(outputs, is_proposal_paired))
        .await;
    let storage = node.storage().clone();
    timeout(Duration::from_secs(5), async {
        while !storage
            .proposals_cloned()
            .await
            .contains_key(&view.view_number)
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the node persists the proposal");

    let restarted = restart(node, node_index).await;
    let served = restarted
        .consensus()
        .signed_proposals_for_fetch(&view.view_number);
    let [served] = served.as_slice() else {
        panic!("one proposal is served for the view, got {}", served.len());
    };
    assert_eq!(served.data, view.proposal.data);
    let leaf: Leaf2<TestTypes> = served.data.clone().into();
    assert!(
        view.leader_public_key
            .validate(&served.signature, leaf.commit().as_ref()),
        "the served proposal carries the leader's signature"
    );

    let mut peer = TestHarness::new(1).await;
    // A commit without its proposal makes the peer fetch it.
    peer.apply_and_process(view.cert2_input());
    peer.message(Message::<TestTypes, Validated> {
        sender: node_key,
        message_type: MessageType::ProposalFetch(ProposalFetchMessage::Response(Box::new(
            (*served).clone(),
        ))),
    });
    timeout(
        Duration::from_secs(5),
        peer.process_until(|inputs| {
            inputs
                .iter()
                .any(|input| matches!(input, ConsensusInput::FetchedProposal(_)))
        }),
    )
    .await
    .expect("the peer accepts the proposal the restarted node serves");
}

/// A stored proposal whose signature is not its leader's, as in rows written
/// before the leader's signature was stored, is restored but not served: the
/// peer fetching it would refuse it.
#[tokio::test]
async fn restarted_node_does_not_serve_a_proposal_its_leader_did_not_sign() {
    let test_data = TestData::new(1).await;
    let view = &test_data.views[0];
    let node_index = 0;
    let node = TestHarness::new(node_index).await;
    let (_, node_private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], node_index);
    node.storage()
        .append_proposal_wrapper(&SignedProposal {
            data: QuorumProposalWrapper::from(view.proposal.data.clone()),
            signature: BLSPubKey::sign(&node_private_key, &[], SchemeId::Bls).unwrap(),
            _pd: PhantomData,
        })
        .await
        .unwrap();

    let restarted = restart(node, node_index).await;
    let consensus = restarted.consensus();
    assert!(
        consensus
            .signed_proposals_for_fetch(&view.view_number)
            .is_empty()
    );
    assert!(
        consensus
            .proposals()
            .contains(view.view_number, proposal_commitment(&view.proposal.data))
    );
}

/// The first block of an epoch carries the Cert2 of the block before it,
/// which the stored proposal has no field for. A node that restarts on that
/// block serves the first block with the Cert2 it persisted for its anchor,
/// so the peer fetching it accepts it.
#[tokio::test]
async fn restarted_node_serves_the_first_block_of_an_epoch_a_peer_accepts() {
    let test_data = TestData::new_with_epoch_height(EPOCH_HEIGHT as usize + 1, EPOCH_HEIGHT).await;
    let [.., boundary, first] = test_data.views.as_slice() else {
        panic!("the views reach past the first epoch");
    };
    assert!(first.proposal.data.next_epoch_justify_qc.is_some());
    let node_index = 0;
    let node = TestHarness::new(node_index).await;
    let node_key = node.connect_info().0;
    store_as_persisted(&node, &first.proposal).await;

    let restarted = restart_at(node, node_index, Some(boundary), PayloadMode::Share, |_| {}).await;
    let served = restarted
        .consensus()
        .signed_proposals_for_fetch(&first.view_number);
    let [served] = served.as_slice() else {
        panic!("one proposal is served for the view, got {}", served.len());
    };
    assert_eq!(served.data, first.proposal.data);

    let mut peer = TestHarness::new(1).await;
    peer.apply_and_process(first.cert2_input());
    peer.message(Message::<TestTypes, Validated> {
        sender: node_key,
        message_type: MessageType::ProposalFetch(ProposalFetchMessage::Response(Box::new(
            (*served).clone(),
        ))),
    });
    timeout(
        Duration::from_secs(5),
        peer.process_until(|inputs| {
            inputs
                .iter()
                .any(|input| matches!(input, ConsensusInput::FetchedProposal(_)))
        }),
    )
    .await
    .expect("the peer accepts the proposal the restarted node serves");
}

/// A restarted node does not serve the first block of an epoch without the
/// Cert2 of the block before it: the peer fetching it would refuse it. Here
/// the node's anchor is an earlier block, so it holds no such Cert2.
#[tokio::test]
async fn restarted_node_does_not_serve_the_first_block_of_an_epoch_without_its_cert2() {
    let test_data = TestData::new_with_epoch_height(EPOCH_HEIGHT as usize + 1, EPOCH_HEIGHT).await;
    let [.., before_boundary, _, first] = test_data.views.as_slice() else {
        panic!("the views reach past the first epoch");
    };
    let node_index = 0;
    let node = TestHarness::new(node_index).await;
    store_as_persisted(&node, &first.proposal).await;

    let restarted = restart_at(
        node,
        node_index,
        Some(before_boundary),
        PayloadMode::Share,
        |_| {},
    )
    .await;
    let consensus = restarted.consensus();
    assert!(
        consensus
            .signed_proposals_for_fetch(&first.view_number)
            .is_empty()
    );
    assert!(
        consensus
            .proposals()
            .contains(first.view_number, proposal_commitment(&first.proposal.data))
    );
}

/// The epoch height of a [`TestHarness`] and of the node [`restart_at`] builds.
const EPOCH_HEIGHT: u64 = 10;

/// A restarted node counts the payloads of the blocks it stored as reconstructed, unless its
/// votes wait for payloads held by a store: then it counts only those a store acknowledged, and
/// asks for the others when it starts.
#[tokio::test]
async fn restarted_node_fetches_the_payloads_no_store_acknowledged() {
    let test_data = TestData::new(2).await;
    let (acked, unacked) = (&test_data.views[0], &test_data.views[1]);
    let node_index = 0;
    let cases = [
        (PayloadMode::Share, [true, true]),
        (PayloadMode::Stored, [true, false]),
    ];
    for (mode, held) in cases {
        let node = TestHarness::new(node_index).await;
        for view in [acked, unacked] {
            store_as_persisted(&node, &view.proposal).await;
        }

        let stored = (acked.view_number, acked.vid_commitment());
        let mut restarted = restart_at(node, node_index, None, mode, |restored| {
            restored.stored_payloads.push(stored)
        })
        .await;
        for (view, held) in [acked, unacked].into_iter().zip(held) {
            let consensus = restarted.consensus();
            assert_eq!(
                consensus.is_reconstructed(view.view_number, view.vid_commitment()),
                held,
                "{mode:?} at {}",
                view.view_number
            );
        }
        restarted.start();
        for (view, held) in [acked, unacked].into_iter().zip(held) {
            let requested = restarted.outbox_mut().iter().any(|output| {
                matches!(
                    output,
                    ConsensusOutput::RequestMissingPayload { view: requested, .. }
                        if *requested == view.view_number
                )
            });
            assert_eq!(requested, !held, "{mode:?} at {}", view.view_number);
        }
    }
}

/// Under `PayloadMode::StoredRecovering` a restarted node falls back from its latest lock to an
/// earlier one if no store acknowledged the latest lock's payload; in the other modes it keeps it.
#[tokio::test]
async fn restarted_node_gives_up_a_lock_without_acknowledged_payload_if_recovering() {
    let test_data = TestData::new(2).await;
    let (earlier, latest) = (&test_data.views[0], &test_data.views[1]);
    let node_index = 0;
    let cases = [
        (PayloadMode::Share, latest),
        (PayloadMode::Stored, latest),
        (PayloadMode::StoredRecovering, earlier),
    ];
    for (mode, locked) in cases {
        let node = TestHarness::new(node_index).await;
        for view in [earlier, latest] {
            store_as_persisted(&node, &view.proposal).await;
        }

        let restarted = restart_at(node, node_index, None, mode, |restored| {
            restored.earlier_locks.push(earlier.cert1.clone());
            restored.locked_qc = Some(latest.cert1.clone());
            restored
                .stored_payloads
                .push((earlier.view_number, earlier.vid_commitment()));
        })
        .await;

        assert_eq!(
            restarted.consensus().lock_view(),
            Some(LockView::of(&locked.cert1)),
            "{mode:?}"
        );
    }
}

/// Write `proposal` to `node`'s storage the way `Storage::append_proposal`
/// does, without running the node up to its view.
async fn store_as_persisted(
    node: &TestHarness,
    proposal: &SignedProposal<TestTypes, Proposal<TestTypes>>,
) {
    node.storage()
        .append_proposal_wrapper(&SignedProposal {
            data: QuorumProposalWrapper::from(proposal.data.clone()),
            signature: proposal.signature.clone(),
            _pd: PhantomData,
        })
        .await
        .unwrap();
}

/// [`restart_at`] genesis: `node` decided nothing.
async fn restart(node: TestHarness, node_index: u64) -> MockCoordinator {
    restart_at(node, node_index, None, PayloadMode::Share, |_| {}).await
}

/// The coordinator `node` restarts as: built by `Coordinator::maker`, as a
/// node builds it, from the proposals `node` persisted.
///
/// `anchor` is the view of the last block it decided, whose leaf and
/// certificates the application persists; `None` if it decided nothing.
async fn restart_at(
    node: TestHarness,
    node_index: u64,
    anchor: Option<&TestView>,
    payload_mode: PayloadMode,
    restore: impl FnOnce(&mut Restored<TestTypes>),
) -> MockCoordinator {
    let epoch_height = EPOCH_HEIGHT;
    let (public_key, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], node_index);
    let state_key_pair = StateKeyPair::generate_from_seed_indexed([0; 32], node_index);
    let storage = node.storage().clone();
    let membership = node.membership().clone();
    drop(node);

    let genesis = HotShotInitializer::<TestTypes>::from_genesis(
        TestInstanceState::default(),
        epoch_height,
        vec![],
        TEST_VERSIONS.vid2,
    )
    .await
    .unwrap();
    let (anchor_leaf, anchor_state, high_qc, anchor_cert2) = match anchor {
        Some(view) => (
            view.leaf.clone(),
            None,
            view.cert1.clone(),
            Some(view.cert2.clone()),
        ),
        None => (
            genesis.anchor_leaf().clone(),
            Some(genesis.anchor_state().clone()),
            genesis.high_qc().clone(),
            None,
        ),
    };
    let initializer = HotShotInitializer::load(
        TestInstanceState::default(),
        epoch_height,
        vec![],
        (anchor_leaf, anchor_state),
        storage.restart_view().await,
        high_qc,
        storage.last_actioned_view().await,
        storage.proposals_cloned().await,
        None,
        None,
    );
    let upgrade_lock = test_upgrade_lock::<TestTypes>();
    let network = Cliquenet::create(
        "test-restart",
        public_key,
        Keypair::derive_from::<BLSPubKey>(&private_key).unwrap(),
        NetAddr::Inet(
            Ipv4Addr::LOCALHOST.into(),
            test_utils::reserve_tcp_port().unwrap(),
        ),
        vec![],
        None,
        upgrade_lock.clone(),
        Box::new(NoMetrics),
    )
    .await
    .unwrap();

    let signer = Signer::new(private_key.clone(), membership.clone());
    let mut restored =
        Restored::from_initializer(&initializer, &membership, None, None, anchor_cert2);
    restore(&mut restored);
    Coordinator::maker()
        .membership_coordinator(membership)
        .network(network)
        .initializer(&initializer)
        .upgrade_lock(upgrade_lock)
        .signer(signer.clone())
        .state_private_key(state_key_pair.sign_key_ref().clone())
        .stake_table_capacity(10)
        .timeout_duration(Duration::from_secs(30))
        .empty_block_delay(Duration::from_secs(1))
        .block_sizes(BTreeMap::new())
        .storage(Storage::new(storage, signer))
        .restored(restored)
        .payload_mode(payload_mode)
        .metrics(&NoMetrics)
        .consensus_metrics(ConsensusMetricsValue::new(&NoMetrics))
        .upgrade_config(UpgradeConfig::default())
        .external_tx(mpsc::unbounded_channel().0)
        .make()
}

/// A restarted node votes and proposes only in views after every view it acted
/// in before the restart.
///
/// It may still time out the view it stopped in, which it resumes in and has
/// to leave. Within one run a view may repeat: a node may act in one view in
/// two epochs.
async fn assert_no_view_reentered(idx: usize, storage: &TestStorage<TestTypes>) {
    let mut latest: Option<ViewNumber> = None;
    for run in storage.action_log_by_run().await {
        if let Some(latest) = latest {
            for (view, action) in &run {
                let allowed = match action {
                    HotShotAction::TimeoutVote => *view >= latest,
                    _ => *view > latest,
                };
                assert!(
                    allowed,
                    "node {idx} recorded {action:?} for view {view} after a restart, having acted \
                     up to view {latest} before it"
                );
            }
        }
        latest = latest.max(run.iter().map(|(view, _)| *view).max());
    }
}
