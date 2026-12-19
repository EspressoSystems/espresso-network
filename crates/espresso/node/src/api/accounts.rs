//! The L1 account of each validator that a stake table or a participation report names.
//!
//! A validator's consensus key changes at the switch to SLH-DSA and its account does not, so the
//! API reports the account next to the key, for clients to follow a validator across the switch.

use espresso_types::{EpochCommittees, ValidatorAccounts};
use hotshot_types::{data::EpochNumber, traits::election::Membership};

/// The accounts of `epoch`'s stake table.
///
/// Memory keeps only the recent stake tables, and storage every table this node has held, so the
/// table is read from storage once it has left memory. What is reported for an epoch then does
/// not depend on which tables happen to be in memory. Empty for a configured table, which names no
/// accounts, and for an epoch this node holds no table for.
pub(crate) async fn epoch_accounts(
    membership: &EpochCommittees,
    epoch: EpochNumber,
) -> ValidatorAccounts {
    membership
        .load_stake_table(epoch)
        .await
        .map(|snapshot| snapshot.accounts().clone())
        .unwrap_or_default()
}

/// The accounts the current participation can name.
///
/// The current participation does not say which epoch it is of. Proposal participation moves to
/// an epoch when the node's view does, so it is of `current`. Vote participation moves when a
/// block of that epoch is decided, which trails the view, so it is of `current` or the one before
/// it. The accounts of both epochs are taken, which serves either: at the switch to SLH-DSA the
/// two name their validators by keys of different schemes. A key names a single account, as the
/// stake table contract rejects a key that was registered before, so the two never disagree.
pub(crate) async fn current_participation_accounts<F>(
    current: EpochNumber,
    accounts_of: impl Fn(EpochNumber) -> F,
) -> ValidatorAccounts
where
    F: Future<Output = ValidatorAccounts>,
{
    let mut accounts = accounts_of(EpochNumber::new(current.saturating_sub(1))).await;
    accounts.extend(accounts_of(current).await);
    accounts
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, future::ready, sync::Arc};

    use alloy::primitives::Address;
    use async_lock::Mutex;
    use espresso_types::{
        AuthenticatedValidatorMap, L1Client, PubKey,
        traits::{MembershipPersistence, PersistenceOptions},
        v0_3::{ChainConfig, Fetcher, RegisteredValidator},
    };
    use hotshot_contract_adapter::stake_table::{Ed448KeyBytes, SlhDsaKeyBytes};
    use hotshot_types::{
        ed448::Ed448PubKey,
        hybrid::HybridPubKey,
        signature_key::BLSPubKey,
        slh_dsa::SlhDsaPubKey,
        traits::signature_key::{SchemeId, SignatureKey},
    };
    use tempfile::TempDir;

    use super::*;
    use crate::{catchup::NullStateCatchup, persistence::fs};

    /// Memory keeps the stake tables of the last 20 epochs, and participation is reported for the
    /// last 100. An epoch in between has the accounts of its stored table, by the keys of the
    /// scheme the table was stored under, however often it is asked for.
    #[tokio::test]
    async fn an_epoch_outside_memory_has_the_accounts_of_its_stored_table() {
        let storage = TempDir::new().unwrap();
        let persistence = fs::Options::new(storage.path().into())
            .create()
            .await
            .unwrap();
        let validators = validators_with_a_key_of_each_scheme();
        let stored = [
            (EpochNumber::new(50), SchemeId::Bls),
            (EpochNumber::new(51), SchemeId::SlhDsa),
        ];
        for (epoch, scheme) in stored {
            persistence
                .store_stake(epoch, validators.clone(), None, None, scheme)
                .await
                .unwrap();
        }
        let membership = configured_membership(persistence);

        for (epoch, scheme) in stored {
            assert!(membership.snapshot(epoch).is_none());

            let first = epoch_accounts(&membership, epoch).await;
            let again = epoch_accounts(&membership, epoch).await;

            let expected: ValidatorAccounts = validators
                .values()
                .map(|validator| (validator.consensus_key(scheme).unwrap(), validator.account))
                .collect();
            assert_eq!(first, expected, "{scheme:?}");
            assert_eq!(again, expected, "{scheme:?}");
        }
        assert!(
            epoch_accounts(&membership, EpochNumber::new(52))
                .await
                .is_empty()
        );
    }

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
                ValidatorAccounts::from([(bls_key(0), stays), (bls_key(1), leaves)]),
            ),
            (
                first_slh_dsa,
                ValidatorAccounts::from([(slh_dsa_key(0), stays), (slh_dsa_key(2), joins)]),
            ),
        ]);
        let accounts_of = |epoch| ready(tables.get(&epoch).cloned().unwrap_or_default());

        let accounts = current_participation_accounts(first_slh_dsa, accounts_of).await;

        assert_eq!(
            accounts,
            ValidatorAccounts::from([
                (bls_key(0), stays),
                (bls_key(1), leaves),
                (slh_dsa_key(0), stays),
                (slh_dsa_key(2), joins),
            ])
        );
    }

    /// Validators as they are at the switch, each with the BLS key it signed with and the SLH-DSA
    /// and Ed448 keys it registered.
    fn validators_with_a_key_of_each_scheme() -> AuthenticatedValidatorMap {
        (0..3)
            .map(|index| {
                let mut validator = RegisteredValidator::mock();
                validator.slh_dsa_key = Some(SlhDsaKeyBytes::from([index; 32]));
                validator.ed448_key = Some(Ed448KeyBytes::from([index; Ed448PubKey::LEN]));
                (validator.account, validator.try_into().unwrap())
            })
            .collect()
    }

    /// A membership holding only the configured stake tables of its first two epochs.
    fn configured_membership(persistence: impl MembershipPersistence + 'static) -> EpochCommittees {
        let fetcher = Fetcher::new(
            Arc::new(NullStateCatchup::default()),
            Arc::new(Mutex::new(persistence)),
            L1Client::new(vec!["http://localhost:3331".parse().unwrap()]).unwrap(),
            ChainConfig::default(),
        );
        EpochCommittees::new(vec![], vec![], None, fetcher, 10, EpochNumber::new(1)).unwrap()
    }

    fn bls_key(index: u64) -> PubKey {
        BLSPubKey::generated_from_seed_indexed([1; 32], index)
            .0
            .into()
    }

    /// A post-quantum consensus key: an SLH-DSA key and an Ed448 key, both of bytes `byte`.
    fn slh_dsa_key(byte: u8) -> PubKey {
        HybridPubKey::new(
            SlhDsaPubKey::try_from(&[byte; 32][..]).unwrap(),
            Ed448PubKey::try_from(&[byte; Ed448PubKey::LEN][..]).unwrap(),
        )
        .into()
    }
}
