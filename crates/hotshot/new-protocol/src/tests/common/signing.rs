//! The membership that test messages are signed for.

use hotshot_example_types::{
    membership::{
        TestableMembership, static_committee::StaticStakeTable, strict_membership::StrictMembership,
    },
    node_stake::{TestNodeStakes, gen_node_lists},
    node_types::TestTypes,
    storage_types::TestStorage,
};
use hotshot_types::{
    data::EpochNumber,
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    signature_key::{BLSPubKey, SchnorrPubKey},
    traits::signature_key::SignatureKey,
};

use super::utils::epoch_length_or_single_epoch;

/// The ten test nodes, whose keys are BLS, at the genesis epoch.
///
/// A signature does not depend on the membership it is made for yet. Once the
/// scheme follows the keys of the epoch's stake table, a stake table of BLS keys
/// keeps these test signatures BLS. Building it needs no runtime.
pub(crate) fn signing_membership() -> EpochMembership<TestTypes> {
    const NODES: u64 = 10;
    const EPOCH_HEIGHT: u64 = 10;
    let members = gen_node_lists(NODES, NODES, &TestNodeStakes::default()).0;
    let (public_key, _) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let membership = StrictMembership::<TestTypes, StaticStakeTable<BLSPubKey, SchnorrPubKey>>::new(
        members.clone(),
        members,
        public_key,
        EPOCH_HEIGHT,
        EpochNumber::genesis(),
    );
    EpochMembershipCoordinator::new(
        membership,
        epoch_length_or_single_epoch(EPOCH_HEIGHT),
        &TestStorage::default(),
    )
    .stake_table_for_epoch(EpochNumber::genesis())
    .expect("the genesis epoch has a stake table")
}
