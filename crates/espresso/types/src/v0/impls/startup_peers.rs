//! The validators a node dials at startup, named by the keys their selection uses.

use std::collections::HashSet;

use hotshot_types::{addr::NetAddr, x25519};
use versions::{SLH_DSA_VERSION, Version};

use crate::{AuthenticatedValidatorMap, PubKey, v0_3::consensus_scheme};

/// The versions at which startup selects the validators active on L1: the running version, and
/// the version that a decided upgrade to the signing version started from.
///
/// The two epochs after that upgrade were selected below the signing version, so they run on BLS
/// keys and may hold validators without an SLH-DSA key.
pub fn startup_selection_versions(
    running: Version,
    upgraded_from: Option<Version>,
) -> Vec<Version> {
    let mut versions = vec![running];
    if let Some(from) = upgraded_from
        && from < SLH_DSA_VERSION
        && running >= SLH_DSA_VERSION
    {
        versions.push(from);
    }
    versions
}

/// The validators of each selection, each named by its key of the scheme of the version it was
/// selected at, with its x25519 key and address. A name is listed once. A validator whose x25519
/// key is `own_x25519` is the node itself and is left out under every name.
pub fn startup_validators<'a>(
    selections: impl IntoIterator<Item = (Version, &'a AuthenticatedValidatorMap)>,
    own_x25519: Option<&x25519::PublicKey>,
) -> Vec<(PubKey, Option<x25519::PublicKey>, Option<NetAddr>)> {
    let mut listed = HashSet::new();
    selections
        .into_iter()
        .flat_map(|(version, validators)| {
            let scheme = consensus_scheme(version);
            validators
                .values()
                .filter_map(move |validator| Some((validator.consensus_key(scheme)?, validator)))
        })
        .filter(|(_, validator)| {
            own_x25519.is_none_or(|own| validator.x25519_key.as_ref() != Some(own))
        })
        .filter(|(key, _)| listed.insert(*key))
        .map(|(key, validator)| (key, validator.x25519_key, validator.p2p_addr.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, U256};
    use hotshot_contract_adapter::stake_table::SlhDsaKeyBytes;
    use hotshot_types::{
        light_client::StateVerKey,
        signature_key::BLSPubKey,
        slh_dsa::SlhDsaPubKey,
        traits::signature_key::{SignatureKey, StateSignatureKey},
    };
    use rstest::rstest;
    use versions::version;

    use super::*;
    use crate::v0_3::{AuthenticatedValidator, RegisteredValidator};

    /// Startup selects at the running version, and also at the old version of a decided upgrade
    /// that crosses the signing version 0.8, running version first. An upgrade on one side of 0.8,
    /// or no upgrade, adds nothing.
    #[rstest]
    #[case::no_upgrade_below_signing(version(0, 7), None, vec![version(0, 7)])]
    #[case::no_upgrade_at_signing(version(0, 8), None, vec![version(0, 8)])]
    #[case::upgrade_to_signing(
        version(0, 8),
        Some(version(0, 7)),
        vec![version(0, 8), version(0, 7)]
    )]
    #[case::upgrade_across_signing(
        version(0, 9),
        Some(version(0, 7)),
        vec![version(0, 9), version(0, 7)]
    )]
    #[case::upgrade_below_signing(version(0, 7), Some(version(0, 6)), vec![version(0, 7)])]
    #[case::upgrade_above_signing(version(0, 9), Some(version(0, 8)), vec![version(0, 9)])]
    fn startup_selects_at_the_old_version_only_across_the_signing_version(
        #[case] running: Version,
        #[case] upgraded_from: Option<Version>,
        #[case] expected: Vec<Version>,
    ) {
        assert_eq!(startup_selection_versions(running, upgraded_from), expected);
    }

    /// A selection below 0.8 names a validator by its BLS key, one at 0.8 or above by its SLH-DSA
    /// key, each with the validator's x25519 key and address.
    #[rstest]
    #[case::new_protocol(version(0, 6), false)]
    #[case::below_signing(version(0, 7), false)]
    #[case::signing(version(0, 8), true)]
    #[case::above_signing(version(0, 9), true)]
    fn startup_validators_name_a_selection_by_its_scheme(
        #[case] selected_at: Version,
        #[case] by_slh_dsa: bool,
    ) {
        let validators = selection([validator(1, Keys::Both)]);

        let listed = startup_validators([(selected_at, &validators)], None);

        let expected = if by_slh_dsa {
            slh_dsa_entry(1)
        } else {
            bls_entry(1)
        };
        assert_eq!(sorted(listed), vec![expected]);
    }

    /// In the two epochs after the upgrade to 0.8, startup lists the BLS-only validator of the 0.7
    /// selection by its BLS key, the SLH-DSA-only validator of the 0.8 selection by its SLH-DSA
    /// key, and the validator with both keys by both, with the same x25519 key and address.
    #[test]
    fn startup_validators_list_both_names_after_the_upgrade_to_signing() {
        let (new, old) = window_selections();

        let listed = startup_validators([(version(0, 8), &new), (version(0, 7), &old)], None);

        assert_eq!(
            sorted(listed),
            sorted(vec![
                bls_entry(1),
                bls_entry(2),
                slh_dsa_entry(2),
                slh_dsa_entry(3)
            ])
        );
    }

    /// A validator without a key of its selection's scheme is left out of that selection; the
    /// other validators of the selection stay.
    #[rstest]
    #[case::slh_dsa_selection_without_slh_dsa_key(version(0, 8), Keys::Bls, slh_dsa_entry(2))]
    #[case::bls_selection_without_bls_key(version(0, 7), Keys::SlhDsa, bls_entry(2))]
    fn startup_validators_leave_out_a_validator_without_the_key_of_its_scheme(
        #[case] selected_at: Version,
        #[case] lacking_keys: Keys,
        #[case] expected: Entry,
    ) {
        let validators = selection([validator(1, lacking_keys), validator(2, Keys::Both)]);

        let listed = startup_validators([(selected_at, &validators)], None);

        assert_eq!(sorted(listed), vec![expected]);
    }

    /// A validator in two selections of the same scheme is listed once.
    #[rstest]
    #[case::bls(version(0, 7), version(0, 6), bls_entry(1))]
    #[case::slh_dsa(version(0, 9), version(0, 8), slh_dsa_entry(1))]
    fn startup_validators_list_a_name_once(
        #[case] first: Version,
        #[case] second: Version,
        #[case] expected: Entry,
    ) {
        let first_validators = selection([validator(1, Keys::Both)]);
        let second_validators = selection([validator(1, Keys::Both)]);

        let listed = startup_validators(
            [(first, &first_validators), (second, &second_validators)],
            None,
        );

        assert_eq!(listed, vec![expected]);
    }

    /// The validator whose x25519 key is the node's own is left out under every name it has; the
    /// other validators stay. Without an own x25519 key nobody is left out.
    #[rstest]
    #[case::bls_only_validator(Some(1))]
    #[case::validator_with_both_keys(Some(2))]
    #[case::slh_dsa_only_validator(Some(3))]
    #[case::key_of_no_validator(Some(9))]
    #[case::no_own_key(None)]
    fn startup_validators_leave_out_the_own_x25519_key_under_every_name(
        #[case] own_seed: Option<u8>,
    ) {
        let (new, old) = window_selections();
        let own_x25519 = own_seed.and_then(x25519_key_of);

        let listed = startup_validators(
            [(version(0, 8), &new), (version(0, 7), &old)],
            own_x25519.as_ref(),
        );

        let expected = [
            (1, bls_entry(1)),
            (2, bls_entry(2)),
            (2, slh_dsa_entry(2)),
            (3, slh_dsa_entry(3)),
        ]
        .into_iter()
        .filter(|(seed, _)| Some(*seed) != own_seed)
        .map(|(_, entry)| entry)
        .collect();
        assert_eq!(sorted(listed), sorted(expected));
    }

    /// No selections, or only empty ones, list no validator.
    #[rstest]
    #[case::no_selections(&[])]
    #[case::empty_selections(&[version(0, 8), version(0, 7)])]
    fn startup_validators_of_empty_selections_are_empty(#[case] selected_at: &[Version]) {
        let empty = AuthenticatedValidatorMap::default();

        let listed = startup_validators(selected_at.iter().map(|at| (*at, &empty)), None);

        assert_eq!(listed, vec![]);
    }

    /// A validator as `startup_validators` lists it: its name, x25519 key and address.
    type Entry = (PubKey, Option<x25519::PublicKey>, Option<NetAddr>);

    /// The consensus keys a test validator registered.
    #[derive(Clone, Copy, Debug)]
    enum Keys {
        Bls,
        SlhDsa,
        Both,
    }

    /// The 0.8 and 0.7 selections of the window after the upgrade to 0.8: validator 1 has only a
    /// BLS key and is in the 0.7 one, validator 3 has only an SLH-DSA key and is in the 0.8 one,
    /// and validator 2 has both keys and is in both.
    fn window_selections() -> (AuthenticatedValidatorMap, AuthenticatedValidatorMap) {
        let new = selection([validator(2, Keys::Both), validator(3, Keys::SlhDsa)]);
        let old = selection([validator(1, Keys::Bls), validator(2, Keys::Both)]);
        (new, old)
    }

    fn selection(
        validators: impl IntoIterator<Item = AuthenticatedValidator<BLSPubKey>>,
    ) -> AuthenticatedValidatorMap {
        validators
            .into_iter()
            .map(|validator| (validator.account, validator))
            .collect()
    }

    fn validator(seed: u8, keys: Keys) -> AuthenticatedValidator<BLSPubKey> {
        let has_bls = matches!(keys, Keys::Bls | Keys::Both);
        let has_slh_dsa = matches!(keys, Keys::SlhDsa | Keys::Both);
        AuthenticatedValidator::try_from(RegisteredValidator {
            account: Address::repeat_byte(seed),
            stake_table_key: has_bls.then(|| bls_key_of(seed)),
            state_ver_key: Some(StateVerKey::generated_from_seed_indexed([seed; 32], 0).0),
            stake: U256::from(100),
            commission: 0,
            delegators: Default::default(),
            authenticated: true,
            x25519_key: x25519_key_of(seed),
            p2p_addr: addr_of(seed),
            slh_dsa_key: has_slh_dsa.then(|| SlhDsaKeyBytes::from(slh_dsa_bytes_of(seed))),
        })
        .unwrap()
    }

    fn bls_entry(seed: u8) -> Entry {
        (
            PubKey::Bls(bls_key_of(seed)),
            x25519_key_of(seed),
            addr_of(seed),
        )
    }

    fn slh_dsa_entry(seed: u8) -> Entry {
        let key = SlhDsaPubKey::try_from(slh_dsa_bytes_of(seed).as_slice()).unwrap();
        (PubKey::SlhDsa(key), x25519_key_of(seed), addr_of(seed))
    }

    fn bls_key_of(seed: u8) -> BLSPubKey {
        BLSPubKey::generated_from_seed_indexed([seed; 32], 0).0
    }

    fn slh_dsa_bytes_of(seed: u8) -> [u8; 32] {
        [seed; 32]
    }

    fn x25519_key_of(seed: u8) -> Option<x25519::PublicKey> {
        Some(
            x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                .unwrap()
                .public_key(),
        )
    }

    fn addr_of(seed: u8) -> Option<NetAddr> {
        Some(format!("127.0.0.{seed}:9000").parse().unwrap())
    }

    /// The entries in a fixed order, so lists compare without their order but with repeats.
    fn sorted(mut entries: Vec<Entry>) -> Vec<Entry> {
        entries.sort();
        entries
    }
}
