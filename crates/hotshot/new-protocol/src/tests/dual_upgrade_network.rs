//! A network of dual-key nodes upgrades to the signing version with votes that
//! carry a BLS and an SLH-DSA signature, and decides the upgrade on a dual
//! certificate.
//!
//! The upgrade is proposed at a view from 5 to 14, decides within 10 views of
//! its proposal and takes effect 20 views after it. Decided epoch roots select
//! subsequent committees.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy::primitives::U256;
use committable::Committable;
use hotshot_example_types::{
    dual_key::{dual_key_validator, switching_membership},
    node_stake::TestNodeStakes,
    node_types::TestTypesDualKey,
    storage_types::TestStorage,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusQc, ConsensusSignature},
    data::{EpochNumber, Leaf2, ViewNumber},
    epoch_membership::EpochMembershipCoordinator,
    message::UpgradeLock,
    simple_certificate::{Certificate2, UpgradeCertificate},
    stake_table::upgrade_threshold,
    traits::signature_key::{SchemeId, SignatureKey},
    upgrade_config::UpgradeConfig,
    utils::is_epoch_root,
};
use versions::{Upgrade, version};

use crate::{
    message::{ConsensusMessage, MessageType},
    tests::common::runner::{DropInbound, MembershipHook, NetworkRunner, NodeAction, NodeChange},
    utils::verify_new_protocol_leaf_chain,
};

const NUM_NODES: usize = 5;
const EPOCH_HEIGHT: u64 = 10;
/// Past the first possible SLH-DSA epoch even for a proposal at the end of the window.
const TARGET_DECISIONS: usize = 55;
const MAX_RUNTIME: Duration = Duration::from_secs(300);

/// Every node decides the upgrade to the signing version on a dual
/// certificate that holds the upgrade threshold, every upgrade vote on the
/// wire is dual-signed, and the nodes run the new version from its first view.
#[tokio::test(flavor = "multi_thread")]
async fn network_upgrades_to_the_signing_version_on_dual_signed_votes() {
    const RESTART_NODE: usize = 4;
    // Even the last proposal in the window activates before the root at height 35.
    const RESTART_VIEW: u64 = 54;
    let wire = Arc::new(Mutex::new(UpgradeVotes::default()));
    let memberships = Arc::new(Mutex::new(Vec::new()));
    let restarted = Arc::clone(&memberships);
    let mut runner = NetworkRunner::<TestTypesDualKey>::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(60)
        .max_runtime(MAX_RUNTIME)
        .upgrade(upgrade())
        .upgrade_config(window(5, 15))
        .drop_inbound(wire_tap(Arc::clone(&wire)))
        .persistent_storage(true)
        .node_changes(vec![(
            RESTART_VIEW,
            vec![NodeChange {
                idx: RESTART_NODE,
                action: NodeAction::Restart,
            }],
        )])
        .membership_hook(Arc::new(move |idx, membership| {
            if idx == RESTART_NODE {
                restarted.lock().unwrap().push(membership.clone());
            }
        }))
        .build();
    runner.run().await.unwrap();

    let certificates = assert_upgraded(runner.node_locks(), runner.node_storages()).await;
    for (node, certificate) in certificates.iter().enumerate() {
        assert_dual_certificate(node, certificate);
    }
    let [_, recovered] = std::mem::take(&mut *memberships.lock().unwrap())
        .try_into()
        .unwrap_or_else(|_| panic!("expected the initial and restarted memberships"));
    let lock = runner.node_locks()[RESTART_NODE].as_ref().unwrap();
    let (anchor, _) = runner.node_storages()[RESTART_NODE]
        .anchor_leaf()
        .await
        .unwrap();
    assert!(anchor.view_number() > ViewNumber::new(RESTART_VIEW));
    verify_switch_from_peer(
        &runner.node_storages()[0],
        &recovered,
        lock,
        ViewNumber::new(RESTART_VIEW),
    )
    .await;
    wire.lock().unwrap().assert_all_dual();
}

/// Locate R on the certified chain, independently of how the membership installs its tables.
async fn verify_switch_from_peer(
    peer: &TestStorage<TestTypesDualKey>,
    recovered: &EpochMembershipCoordinator<TestTypesDualKey>,
    lock: &UpgradeLock<TestTypesDualKey>,
    restart_view: ViewNumber,
) {
    let (chain, cert) = certified_chain(peer).await;
    let root = chain
        .iter()
        .find(|leaf| {
            is_epoch_root(leaf.height(), EPOCH_HEIGHT)
                && leaf.block_header().version == versions::SLH_DSA_VERSION
        })
        .expect("first decided 0.8 root");
    let signing_epoch = root.epoch(EPOCH_HEIGHT).unwrap() + 2;
    let first_slh = *recovered.epoch_length().first_block(signing_epoch).unwrap();
    let first = chain
        .iter()
        .find(|leaf| leaf.height() == first_slh)
        .unwrap();
    assert!(first.view_number() < restart_view);
    for pair in chain.windows(2) {
        let (parent, child) = (&pair[0], &pair[1]);
        assert_eq!(
            parent.block_header().version,
            lock.version(parent.view_number()).unwrap()
        );
        let expected = if parent.height() < first_slh {
            SchemeId::Bls
        } else {
            SchemeId::SlhDsa
        };
        let scheme = match &child.justify_qc().signatures {
            Some(ConsensusQc::Bls(..)) => SchemeId::Bls,
            Some(ConsensusQc::SlhDsa(_)) => SchemeId::SlhDsa,
            other => panic!("unexpected QC on block {}: {other:?}", parent.height()),
        };
        assert_eq!(
            scheme,
            expected,
            "block {}, first SLH-DSA epoch {signing_epoch}",
            parent.height()
        );
    }
    let last_bls = first_slh - 1;
    let expected_leaf = first.parent_commitment();
    let verified = verify_new_protocol_leaf_chain(chain, recovered, last_bls, lock, cert)
        .await
        .expect("restarted node verifies ancestry across the signing boundary");
    assert_eq!(verified.commit(), expected_leaf);
}

/// Follow the certified tip's ancestry, including blocks decided by a descendant's Cert2.
async fn certified_chain(
    peer: &TestStorage<TestTypesDualKey>,
) -> (Vec<Leaf2<TestTypesDualKey>>, Certificate2<TestTypesDualKey>) {
    let cert = peer
        .cert2s()
        .await
        .into_iter()
        .max_by_key(|cert| cert.data.block_number)
        .unwrap();
    let mut leaves: BTreeMap<_, _> = peer
        .proposals_cloned()
        .await
        .into_values()
        .map(|proposal| Leaf2::from(proposal.data))
        .map(|leaf| (leaf.commit(), leaf))
        .collect();
    let mut tip = cert.data.leaf_commit;
    let mut chain = Vec::new();
    loop {
        let leaf = leaves.remove(&tip).expect("certified ancestor is stored");
        let height = leaf.height();
        tip = leaf.parent_commitment();
        chain.push(leaf);
        if height == 1 {
            break;
        }
    }
    chain.reverse();
    (chain, cert)
}

/// With two of the five nodes registered under SLH-DSA keys they do not hold,
/// in every node's membership, those two cannot sign with both keys. The other
/// three vote with both keys, but hold less than the upgrade threshold, so no
/// node decides the upgrade.
#[tokio::test(flavor = "multi_thread")]
async fn network_below_the_threshold_of_registered_keys_does_not_upgrade() {
    const MISREGISTERED: [usize; 2] = [3, 4];
    let validators = validators();
    let total = U256::from(NUM_NODES);
    let able = U256::from(NUM_NODES - MISREGISTERED.len());
    assert!(
        able < upgrade_threshold(total),
        "the test needs the nodes with their own keys below the threshold"
    );
    let wrong_keys: Vec<_> = MISREGISTERED
        .iter()
        .map(|&node| {
            let stranger = dual_key_validator([1; 32], node as u64, U256::from(1), true);
            (
                key_of(&validators[node], SchemeId::Bls),
                key_of(&stranger, SchemeId::SlhDsa),
            )
        })
        .collect();
    let hook: MembershipHook<TestTypesDualKey> = Arc::new(move |_, coordinator| {
        for (bls_key, slh_dsa_key) in &wrong_keys {
            coordinator
                .membership()
                .register_slh_dsa_key(*bls_key, *slh_dsa_key);
        }
    });

    let able_keys: BTreeSet<_> = (0..NUM_NODES)
        .filter(|node| !MISREGISTERED.contains(node))
        .map(|node| key_of(&validators[node], SchemeId::Bls))
        .collect();

    let wire = Arc::new(Mutex::new(UpgradeVotes::default()));
    let mut runner = NetworkRunner::<TestTypesDualKey>::builder()
        .num_nodes(NUM_NODES)
        .epoch_height(EPOCH_HEIGHT)
        .target_decisions(TARGET_DECISIONS)
        .max_runtime(MAX_RUNTIME)
        .upgrade(upgrade())
        .upgrade_config(window(5, 15))
        .drop_inbound(wire_tap(Arc::clone(&wire)))
        .membership_hook(hook)
        .build();
    runner.run().await.unwrap();

    let (anchor, qc) = runner.node_storages()[0].anchor_leaf().await.unwrap();
    assert_eq!(anchor.block_header().version, upgrade().base);
    assert!(matches!(qc.signatures, Some(ConsensusQc::Bls(..))));
    let wire = wire.lock().unwrap();
    wire.assert_all_dual();
    assert_eq!(
        wire.voters, able_keys,
        "the nodes with their own registered keys, and only they, voted for the upgrade"
    );
    for (node, lock) in runner.node_locks().iter().enumerate() {
        let lock = lock.as_ref().expect("node ran");
        assert!(
            lock.decided_upgrade_cert().is_none(),
            "node {node} decided the upgrade without the threshold of registered keys"
        );
    }
}

fn upgrade() -> Upgrade {
    Upgrade::new(version(0, 7), version(0, 8))
}

/// Proposing open for views [start, stop); voting and times unrestricted.
fn window(start: u64, stop: u64) -> UpgradeConfig {
    UpgradeConfig {
        start_proposing_view: start,
        stop_proposing_view: stop,
        start_voting_view: 0,
        stop_voting_view: u64::MAX,
        start_proposing_time: 0,
        stop_proposing_time: u64::MAX,
        start_voting_time: 0,
        stop_voting_time: u64::MAX,
    }
}

/// Every node decided and stored the upgrade, runs the new version from its
/// first view, and decided past that view. Returns each node's decided
/// upgrade certificate.
async fn assert_upgraded(
    locks: &[Option<UpgradeLock<TestTypesDualKey>>],
    storages: &[TestStorage<TestTypesDualKey>],
) -> Vec<UpgradeCertificate<TestTypesDualKey>> {
    let mut certificates = Vec::new();
    for (node, (lock, storage)) in locks.iter().zip(storages).enumerate() {
        let lock = lock.as_ref().expect("node ran");
        let certificate = lock
            .decided_upgrade_cert()
            .unwrap_or_else(|| panic!("node {node} did not decide the upgrade"));
        assert_eq!(certificate.data.old_version, upgrade().base, "node {node}");
        assert_eq!(
            certificate.data.new_version,
            upgrade().target,
            "node {node}"
        );
        let first_view = certificate.data.new_version_first_view;
        assert_eq!(
            lock.version(first_view - 1).unwrap(),
            upgrade().base,
            "node {node}: the version before the first view"
        );
        assert_eq!(
            lock.version(first_view).unwrap(),
            upgrade().target,
            "node {node}: the version at the first view"
        );
        assert!(
            storage.decided_upgrade_certificate().await.is_some(),
            "node {node} did not persist the decided upgrade certificate"
        );
        let (anchor, _) = storage
            .anchor_leaf()
            .await
            .unwrap_or_else(|| panic!("node {node} has no decided anchor"));
        assert!(
            anchor.view_number() > first_view,
            "node {node} decided nothing after view {first_view}, the first of the new version"
        );
        certificates.push(certificate);
    }
    certificates
}

/// `certificate` is dual, its signers hold the upgrade threshold, and it
/// checks against the BLS stake table and the keys registered for the
/// signers.
fn assert_dual_certificate(node: usize, certificate: &UpgradeCertificate<TestTypesDualKey>) {
    let qc = certificate
        .signatures
        .as_ref()
        .unwrap_or_else(|| panic!("node {node}: the upgrade certificate has no signatures"));
    assert!(
        matches!(qc, ConsensusQc::Dual(..)),
        "node {node}: the upgrade certificate is not dual: {qc:?}"
    );

    let validators = validators();
    let entries = bls_stake_table(&validators);
    let total: U256 = entries.iter().map(|entry| entry.stake_amount).sum();
    let signed: U256 = qc
        .signer_bits()
        .iter_ones()
        .map(|index| entries[index].stake_amount)
        .sum();
    assert!(
        signed >= upgrade_threshold(total),
        "node {node}: the signers hold {signed} of {total} stake"
    );

    let registered: Vec<_> = entries
        .iter()
        .map(|entry| {
            validators
                .iter()
                .find(|validator| key_of(validator, SchemeId::Bls) == entry.stake_key)
                .map(|validator| key_of(validator, SchemeId::SlhDsa))
        })
        .collect();
    let params = ConsensusPubKey::public_parameter(&entries, upgrade_threshold(total));
    ConsensusPubKey::check_dual(
        &params,
        &registered,
        certificate.vote_commitment().as_ref(),
        qc,
    )
    .unwrap_or_else(|err| panic!("node {node}: the upgrade certificate does not check: {err}"));
}

/// The BLS stake table every node's membership holds before the switch, in its
/// order.
fn bls_stake_table(
    validators: &[ValidatorConfig<TestTypesDualKey>],
) -> Vec<<ConsensusPubKey as SignatureKey>::StakeTableEntry> {
    let membership = switching_membership(
        validators,
        validators,
        EPOCH_HEIGHT,
        EpochNumber::genesis(),
        None,
    );
    let coordinator = EpochMembershipCoordinator::new(
        membership,
        std::num::NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
        &TestStorage::<TestTypesDualKey>::default(),
    );
    coordinator
        .stake_table_for_epoch(EpochNumber::genesis())
        .expect("the first epoch holds a stake table")
        .stake_table()
        .map(|peer| peer.stake_table_entry.clone())
        .collect()
}

/// The validators the runner gives its nodes: of seed `[0; 32]`, with the
/// stake a `TestTypes` node of the same index has, each in the DA committee.
fn validators() -> Vec<ValidatorConfig<TestTypesDualKey>> {
    (0..NUM_NODES as u64)
        .map(|index| dual_key_validator([0; 32], index, TestNodeStakes::default().get(index), true))
        .collect()
}

fn key_of(validator: &ValidatorConfig<TestTypesDualKey>, scheme: SchemeId) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, scheme)
        .expect("a dual-key validator holds both secrets")
}

/// A drop predicate that drops nothing, and notes the voter and the signature
/// form of every upgrade vote a node receives.
fn wire_tap(votes: Arc<Mutex<UpgradeVotes>>) -> DropInbound<TestTypesDualKey> {
    Arc::new(move |_node, message| {
        if let MessageType::Consensus(ConsensusMessage::UpgradeVote(vote)) = &message.message_type {
            votes.lock().unwrap().note(&vote.signature);
        }
        false
    })
}

/// How many upgrade votes were seen on the wire, which keys sent them, and
/// which were not dual.
#[derive(Default)]
struct UpgradeVotes {
    seen: usize,
    voters: BTreeSet<ConsensusPubKey>,
    not_dual: Vec<String>,
}

impl UpgradeVotes {
    fn note(&mut self, (voter, signature): &(ConsensusPubKey, ConsensusSignature)) {
        self.seen += 1;
        self.voters.insert(*voter);
        if !matches!(signature, ConsensusSignature::Dual(..)) {
            self.not_dual.push(format!("{signature:?}"));
        }
    }

    fn assert_all_dual(&self) {
        assert!(self.seen > 0, "no upgrade vote was seen on the wire");
        assert!(
            self.not_dual.is_empty(),
            "{} of {} upgrade votes are not dual: {:?}",
            self.not_dual.len(),
            self.seen,
            self.not_dual
        );
    }
}
