//! The L1 account of each validator that a stake table or a participation report names.
//!
//! A validator's consensus key changes at the switch to SLH-DSA and its account does not, so the
//! API reports the account next to the key, for clients to follow a validator across the switch.

use std::collections::HashMap;

use alloy::primitives::Address;
use espresso_types::{EpochCommittees, PubKey};
use hotshot_types::{data::EpochNumber, traits::election::Membership};

/// The L1 account of each validator, by the key a stake table names it by.
pub(crate) type Accounts = HashMap<PubKey, Address>;

/// The accounts of `epoch`'s stake table.
///
/// Empty for a configured table, which names no accounts, and for an epoch whose table is not in
/// memory.
pub(crate) fn epoch_accounts(membership: &EpochCommittees, epoch: EpochNumber) -> Accounts {
    membership
        .snapshot(epoch)
        .map(|snapshot| snapshot.accounts().clone())
        .unwrap_or_default()
}

/// The accounts the current participation can name.
///
/// The current participation follows decided blocks, so its epoch is `current` or the one before
/// it. At the switch to SLH-DSA those two name their validators by keys of different schemes, so
/// both are taken. A key names a single account, as the stake table contract rejects a key that
/// was registered before, so the two never disagree.
pub(crate) async fn current_participation_accounts<F>(
    current: EpochNumber,
    accounts_of: impl Fn(EpochNumber) -> F,
) -> Accounts
where
    F: Future<Output = Accounts>,
{
    let mut accounts = accounts_of(EpochNumber::new(current.saturating_sub(1))).await;
    accounts.extend(accounts_of(current).await);
    accounts
}
