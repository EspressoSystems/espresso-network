//! `EpochMembership::signature_scheme` over the test membership,
//! `StrictMembership` with `TestTypes`, whose stake tables hold BLS keys.
//!
//! An epoch signs with the scheme of the keys in its stake table. So every
//! epoch of these memberships reports `SchemeId::Bls`, whichever way the
//! membership of the epoch was obtained.

use hotshot_example_types::{
    membership::{
        TestableMembership, static_committee::StaticStakeTable, strict_membership::StrictMembership,
    },
    node_stake::{TestNodeStakes, gen_node_lists},
    node_types::TestTypes,
    storage_types::TestStorage,
};
use hotshot_types::{
    PeerConfig,
    data::EpochNumber,
    drb::DrbResult,
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    signature_key::{BLSPubKey, SchnorrPubKey},
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey},
    },
};

use super::common::{signing::test_memberships, utils::epoch_length_or_single_epoch};

type TestMembership = StrictMembership<TestTypes, StaticStakeTable<BLSPubKey, SchnorrPubKey>>;

const EPOCH_HEIGHT: u64 = 10;

/// The DRB result of the epochs a test registers.
const DRB: DrbResult = [7; 32];

/// The epochs that [`with_later_epochs`] registers. Their stake tables hold
/// other keys than the genesis members.
const LATER_EPOCHS: [u64; 6] = [3, 4, 5, 6, 7, 8];

/// Both epochs that run on the genesis stake table, the first epoch and the
/// one after it, sign with BLS.
#[test]
fn genesis_epochs_sign_with_bls() {
    let coordinator = test_memberships();
    let epochs = [EpochNumber::genesis(), EpochNumber::genesis() + 1];
    for (label, membership) in memberships(&coordinator, epochs) {
        assert_eq!(membership.signature_scheme(), SchemeId::Bls, "{label}");
    }
}

/// A chain whose epochs start after genesis signs with BLS in its first two
/// epochs.
#[test]
fn first_epochs_after_genesis_sign_with_bls() {
    let first_epoch = EpochNumber::new(5);
    let coordinator = coordinator(new_membership(first_epoch));
    for (label, membership) in memberships(&coordinator, [first_epoch, first_epoch + 1]) {
        assert_eq!(membership.signature_scheme(), SchemeId::Bls, "{label}");
    }
}

/// Epochs after the genesis pair, whose stake tables hold other BLS keys than
/// the genesis members, sign with BLS.
#[test]
fn later_epochs_sign_with_bls() {
    let coordinator = coordinator(with_later_epochs(new_membership(EpochNumber::genesis())));
    for (label, membership) in memberships(&coordinator, LATER_EPOCHS.map(EpochNumber::new)) {
        assert_eq!(membership.signature_scheme(), SchemeId::Bls, "{label}");
    }
}

/// The rule behind the scheme: in every epoch, it is the scheme of each key in
/// the epoch's stake table and DA stake table.
#[test]
fn every_epoch_signs_with_the_scheme_of_its_keys() {
    let genesis = test_memberships();
    let later = coordinator(with_later_epochs(new_membership(EpochNumber::genesis())));
    let mut all = memberships(
        &genesis,
        [EpochNumber::genesis(), EpochNumber::genesis() + 1],
    );
    all.extend(memberships(&later, LATER_EPOCHS.map(EpochNumber::new)));
    for (label, membership) in &all {
        assert_ne!(membership.stake_table().len(), 0, "{label}: stake");
        assert_ne!(membership.da_stake_table().len(), 0, "{label}: DA stake");
    }

    for (label, membership) in &all {
        assert_scheme_of_the_keys(label, membership);
    }
}

/// An epoch without keys in its stake tables reports the first scheme, BLS.
#[test]
fn epoch_with_empty_stake_tables_signs_with_bls() {
    let empty = EpochNumber::new(3);
    let membership = new_membership(EpochNumber::genesis());
    membership.add_quorum_committee(empty, vec![]);
    membership.add_da_committee(empty, vec![]);
    membership.register_epoch(empty, DRB);
    let coordinator = coordinator(membership);
    let all = memberships(&coordinator, [empty]);
    for (label, membership) in &all {
        assert_eq!(membership.stake_table().len(), 0, "{label}: no stake");
        assert_eq!(membership.da_stake_table().len(), 0, "{label}: no DA stake");
    }

    for (label, membership) in &all {
        assert_eq!(membership.signature_scheme(), SchemeId::Bls, "{label}");
    }
}

/// Asserts the rule for one epoch: its scheme is the scheme of each key in its
/// stake table and DA stake table.
fn assert_scheme_of_the_keys(label: &str, membership: &EpochMembership<TestTypes>) {
    let scheme = membership.signature_scheme();
    for peer in membership.stake_table().chain(membership.da_stake_table()) {
        let key = BLSPubKey::public_key(&peer.stake_table_entry);
        assert_eq!(scheme, key.scheme(), "{label}: key {key}");
    }
}

/// The membership of each of `epochs` through both ways to get it: with its
/// stake table, and with its randomized stake table. Each comes with a label
/// that names the way and the epoch.
fn memberships(
    coordinator: &EpochMembershipCoordinator<TestTypes>,
    epochs: impl IntoIterator<Item = EpochNumber>,
) -> Vec<(String, EpochMembership<TestTypes>)> {
    let mut memberships = Vec::new();
    for epoch in epochs {
        let stake_table = coordinator
            .stake_table_for_epoch(epoch)
            .unwrap_or_else(|err| panic!("epoch {epoch} has a stake table: {err}"));
        let randomized = coordinator
            .membership_for_epoch(epoch)
            .unwrap_or_else(|err| panic!("epoch {epoch} has a randomized stake table: {err}"));
        memberships.push((format!("stake_table_for_epoch({epoch})"), stake_table));
        memberships.push((format!("membership_for_epoch({epoch})"), randomized));
    }
    memberships
}

fn coordinator(membership: TestMembership) -> EpochMembershipCoordinator<TestTypes> {
    EpochMembershipCoordinator::new(
        membership,
        epoch_length_or_single_epoch(EPOCH_HEIGHT),
        &TestStorage::<TestTypes>::default(),
    )
}

/// A membership whose genesis members are the first ten test nodes.
fn new_membership(first_epoch: EpochNumber) -> TestMembership {
    let members = nodes()[..10].to_vec();
    let (public_key, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    TestMembership::new(
        members.clone(),
        members,
        public_key,
        EPOCH_HEIGHT,
        first_epoch,
    )
}

/// Registers [`LATER_EPOCHS`]: from epoch 3 on with one committee of test
/// nodes that are not genesis members, and from epoch 6 on with another.
fn with_later_epochs(membership: TestMembership) -> TestMembership {
    let nodes = nodes();
    for (first_epoch, quorum, da) in [(3, 10..16, 12..15), (6, 14..20, 16..18)] {
        let first_epoch = EpochNumber::new(first_epoch);
        membership.add_quorum_committee(first_epoch, nodes[quorum].to_vec());
        membership.add_da_committee(first_epoch, nodes[da].to_vec());
    }
    for epoch in LATER_EPOCHS {
        membership.register_epoch(EpochNumber::new(epoch), DRB);
    }
    membership
}

/// Twenty test nodes, whose keys are BLS.
fn nodes() -> Vec<PeerConfig<TestTypes>> {
    gen_node_lists(20, 20, &TestNodeStakes::default()).0
}
