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

#[cfg(test)]
mod tests {
    use std::future::ready;

    use hotshot_types::{
        signature_key::BLSPubKey, slh_dsa::SlhDsaPubKey, traits::signature_key::SignatureKey,
    };

    use super::*;

    /// The epoch before the switch names validators by BLS key and the epoch of the switch by
    /// SLH-DSA key. The current participation of either names an account.
    #[tokio::test]
    async fn current_participation_at_the_switch_has_the_accounts_of_both_schemes() {
        let (last_bls, first_slh_dsa) = (EpochNumber::new(11), EpochNumber::new(12));
        let (stays, leaves, joins) = (
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            Address::repeat_byte(3),
        );
        let tables = HashMap::from([
            (
                last_bls,
                Accounts::from([(bls_key(0), stays), (bls_key(1), leaves)]),
            ),
            (
                first_slh_dsa,
                Accounts::from([(slh_dsa_key(0), stays), (slh_dsa_key(2), joins)]),
            ),
        ]);
        let accounts_of = |epoch| ready(tables.get(&epoch).cloned().unwrap_or_default());

        let accounts = current_participation_accounts(first_slh_dsa, accounts_of).await;

        assert_eq!(
            accounts,
            Accounts::from([
                (bls_key(0), stays),
                (bls_key(1), leaves),
                (slh_dsa_key(0), stays),
                (slh_dsa_key(2), joins),
            ])
        );
    }

    fn bls_key(index: u64) -> PubKey {
        BLSPubKey::generated_from_seed_indexed([1; 32], index)
            .0
            .into()
    }

    fn slh_dsa_key(byte: u8) -> PubKey {
        SlhDsaPubKey::try_from(&[byte; 32][..]).unwrap().into()
    }
}
