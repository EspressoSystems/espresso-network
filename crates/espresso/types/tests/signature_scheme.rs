//! `EpochMembership::signature_scheme` over the production membership,
//! `EpochCommittees` with `SeqTypes`, whose stake tables hold BLS keys.
//!
//! An epoch signs with the scheme of the keys in its stake table. So every
//! epoch of these memberships reports `SchemeId::Bls`, whichever way the
//! membership of the epoch was obtained.
//!
//! These tests cover the two epochs that `EpochCommittees::new` seeds. A
//! later epoch takes its stake table from L1 or from a
//! `MembershipPersistence`; the tests of the test membership in
//! `hotshot-new-protocol` cover later epochs.

use std::num::NonZeroU64;

use alloy::primitives::U256;
use espresso_types::{EpochCommittees, SeqTypes, v0_3::Fetcher};
use hotshot_example_types::storage_types::TestStorage;
use hotshot_types::{
    PeerConfig, ValidatorConfig,
    data::EpochNumber,
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    signature_key::BLSPubKey,
    traits::{
        election::Membership,
        signature_key::{SchemeId, SignatureKey},
    },
};

/// Blocks per epoch, as in the other `EpochCommittees` tests.
const EPOCH_HEIGHT: u64 = 100;

/// First epochs of the chains under test: genesis, and an epoch after it, as
/// for a chain that started epochs at an upgrade.
const FIRST_EPOCHS: [u64; 2] = [1, 7];

/// The first epoch and the one after it sign with BLS.
#[tokio::test]
async fn first_epochs_sign_with_bls() {
    let all: Vec<_> = FIRST_EPOCHS
        .map(EpochNumber::new)
        .into_iter()
        .flat_map(|first_epoch| first_two_epochs(committees(first_epoch)))
        .collect();

    for (label, membership) in all {
        assert_eq!(membership.signature_scheme(), SchemeId::Bls, "{label}");
    }
}

/// The rule behind the scheme: in every epoch, it is the scheme of each key in
/// the epoch's stake table and DA stake table. The second epoch has a DA
/// committee of other keys than the stake table.
#[tokio::test]
async fn every_epoch_signs_with_the_scheme_of_its_keys() {
    let all: Vec<_> = FIRST_EPOCHS
        .map(EpochNumber::new)
        .into_iter()
        .flat_map(|first_epoch| {
            let committees = committees(first_epoch);
            committees.add_da_committee(first_epoch + 1, peers(43, 3));
            first_two_epochs(committees)
        })
        .collect();
    for (label, membership) in &all {
        assert_ne!(membership.stake_table().len(), 0, "{label}: stake");
        assert_ne!(membership.da_stake_table().len(), 0, "{label}: DA stake");
    }

    for (label, membership) in &all {
        assert_scheme_of_the_keys(label, membership);
    }
}

/// An epoch without keys in its stake tables reports the first scheme, BLS.
#[tokio::test]
async fn epoch_with_empty_stake_tables_signs_with_bls() {
    let committees = EpochCommittees::new(
        vec![],
        vec![],
        None,
        Fetcher::mock(),
        EPOCH_HEIGHT,
        EpochNumber::genesis(),
    )
    .expect("genesis without duplicate keys");
    let all = first_two_epochs(committees);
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
fn assert_scheme_of_the_keys(label: &str, membership: &EpochMembership<SeqTypes>) {
    let scheme = membership.signature_scheme();
    for peer in membership.stake_table().chain(membership.da_stake_table()) {
        let key = BLSPubKey::public_key(&peer.stake_table_entry);
        assert_eq!(scheme, key.scheme(), "{label}: key {key}");
    }
}

/// The membership of the first epoch of `committees` and of the epoch after
/// it, through both ways to get it: with its stake table, and with its
/// randomized stake table. Each comes with a label that names the way and the
/// epoch.
fn first_two_epochs(committees: EpochCommittees) -> Vec<(String, EpochMembership<SeqTypes>)> {
    let first_epoch = committees.first_epoch();
    let coordinator = EpochMembershipCoordinator::new(
        committees,
        NonZeroU64::new(EPOCH_HEIGHT).expect("a nonzero epoch height"),
        &TestStorage::<SeqTypes>::default(),
    );
    let mut memberships = Vec::new();
    for epoch in [first_epoch, first_epoch + 1] {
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

/// The membership of a chain whose epochs start at `first_epoch`, with four
/// genesis members that are also the DA committee.
fn committees(first_epoch: EpochNumber) -> EpochCommittees {
    let members = peers(42, 4);
    EpochCommittees::new(
        members.clone(),
        members,
        None,
        Fetcher::mock(),
        EPOCH_HEIGHT,
        first_epoch,
    )
    .expect("genesis without duplicate keys")
}

/// `count` nodes with keys from `seed`, each with stake.
fn peers(seed: u8, count: u64) -> Vec<PeerConfig<SeqTypes>> {
    (0..count)
        .map(|index| {
            ValidatorConfig::<SeqTypes>::generated_from_seed_indexed(
                [seed; 32],
                index,
                U256::from(100),
                true,
            )
            .public_config()
        })
        .collect()
}
