//! The signer that test messages are signed with.

use std::sync::LazyLock;

use hotshot_example_types::{
    membership::{
        TestableMembership, static_committee::StaticStakeTable, strict_membership::StrictMembership,
    },
    node_stake::{TestNodeStakes, gen_node_lists},
    node_types::TestTypes,
    storage_types::TestStorage,
};
use hotshot_types::{
    consensus_signature::ConsensusPrivKey,
    data::EpochNumber,
    drb::INITIAL_DRB_RESULT,
    epoch_membership::EpochMembershipCoordinator,
    signature_key::{BLSPubKey, SchnorrPubKey},
    signer::Signer,
    traits::signature_key::SignatureKey,
};

use super::utils::epoch_length_or_single_epoch;

/// The memberships of the ten test nodes, whose keys are BLS. They hold the
/// stake tables of epochs 0 to 10, so a test signer signs for any of them.
/// Building them needs no runtime, and it happens once.
static MEMBERSHIPS: LazyLock<EpochMembershipCoordinator<TestTypes>> = LazyLock::new(|| {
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
    // The first epoch and the one after it hold their stake tables already.
    for epoch in std::iter::once(0).chain(3..=10) {
        membership.register_epoch(EpochNumber::new(epoch), INITIAL_DRB_RESULT);
    }
    EpochMembershipCoordinator::new(
        membership,
        epoch_length_or_single_epoch(EPOCH_HEIGHT),
        &TestStorage::default(),
    )
});

/// The memberships of the ten test nodes, for a test that builds its own signer.
pub(crate) fn test_memberships() -> EpochMembershipCoordinator<TestTypes> {
    MEMBERSHIPS.clone()
}

/// A signer for `private_key` over the memberships of the ten test nodes.
///
/// It signs with the scheme of the message epoch's stake table. These stake
/// tables hold BLS keys, so its signatures are BLS.
pub(crate) fn test_signer(private_key: &ConsensusPrivKey) -> Signer<TestTypes> {
    Signer::new(private_key.clone(), test_memberships())
}
