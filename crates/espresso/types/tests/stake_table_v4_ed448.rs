//! The Ed448 key of the StakeTableV4 events applied to the stake table state.
//!
//! A validator's SLH-DSA key and Ed448 key are a pair: an event sets both or neither. A
//! registration whose post-quantum proofs fail, or whose post-quantum keys are used, registers the
//! validator without either key. A key update in that case is skipped. Like the SLH-DSA keys, the
//! Ed448 keys stay used once set, and the set of used Ed448 keys is part of the state's hash and
//! RLP, from the first key on.
//!
//! An event that is not applied must leave the state as it was, so every skip is checked against
//! the bytes and the hash of the state before it.

use std::collections::HashSet;

use alloy::primitives::{Address, Bytes, U256};
use alloy_rlp::{Decodable, Encodable};
use committable::{Commitment, Committable, RawCommitmentBuilder};
use espresso_types::{
    StakeTableState,
    testing::{
        TestValidator, key_update_v4, register_v4, slh_dsa_key_bytes as key_bytes,
        slh_dsa_key_update, slh_dsa_proof,
    },
    v0_3::{ExpectedStakeTableError, StakeTableEvent},
};
use hotshot_contract_adapter::{
    sol_types::{
        StakeTableV3::{ValidatorExitV2, ValidatorRegisteredV3},
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    },
    stake_table::{Ed448KeyBytes, SlhDsaKeyBytes, sign_address_ed448},
};
use hotshot_types::{ed448::Ed448PrivKey, light_client::StateVerKey, slh_dsa::SlhDsaPrivKey};

#[test]
fn registration_sets_both_post_quantum_keys() {
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();

    apply(
        &mut state,
        registration(&validator, &slh_dsa_key, &ed448_key),
    );

    let registered = &state.validators()[&validator.account];
    assert_eq!(registered.slh_dsa_key, Some(key_bytes(&slh_dsa_key)));
    assert_eq!(registered.ed448_key, Some(ed448_key_bytes(&ed448_key)));
    assert!(registered.authenticated);
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&slh_dsa_key)])
    );
    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([ed448_key_bytes(&ed448_key)])
    );
}

/// The contract does not verify the Ed448 proof, and later events name the account, so the
/// registration stands. Consensus names a validator by both keys, so a failed Ed448 proof drops
/// the SLH-DSA key too.
#[test]
fn registration_with_a_bad_ed448_proof_registers_without_either_key() {
    let validator = TestValidator::random();
    let event = register_v4(&validator, &SlhDsaPrivKey::generate().unwrap());

    for BadEd448Proof { case, key, proof } in bad_ed448_proofs(validator.account) {
        let mut state = StakeTableState::default();
        apply(
            &mut state,
            ValidatorRegisteredV4 {
                ed448VK: key,
                ed448Sig: proof,
                ..event.clone()
            },
        );

        let registered = &state.validators()[&validator.account];
        assert!(registered.authenticated, "{case}");
        assert_eq!(
            registered.state_ver_key,
            Some(schnorr_key(&validator)),
            "{case}"
        );
        assert_eq!(registered.slh_dsa_key, None, "{case}");
        assert_eq!(registered.ed448_key, None, "{case}");
        assert!(state.used_slh_dsa_keys().is_empty(), "{case}");
        assert!(state.used_ed448_keys().is_empty(), "{case}");
    }
}

#[test]
fn registration_with_a_bad_slh_dsa_proof_registers_without_either_key() {
    let validator = TestValidator::random();
    let mut state = StakeTableState::default();
    let mut event = registration(
        &validator,
        &SlhDsaPrivKey::generate().unwrap(),
        &Ed448PrivKey::generate().unwrap(),
    );
    event.slhDsaSig = slh_dsa_proof(&SlhDsaPrivKey::generate().unwrap(), validator.account);

    apply(&mut state, event);

    let registered = &state.validators()[&validator.account];
    assert!(registered.authenticated);
    assert_eq!(registered.slh_dsa_key, None);
    assert_eq!(registered.ed448_key, None);
    assert!(state.used_slh_dsa_keys().is_empty());
    assert!(state.used_ed448_keys().is_empty());
}

/// The first validator in L1 order keeps the key. The second one's Ed448 key is unused, and stays
/// unused: it was never on a record.
#[test]
fn registration_with_a_used_slh_dsa_key_registers_without_either_key() {
    let first = TestValidator::random();
    let second = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let first_ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&first, &slh_dsa_key, &first_ed448_key),
    );

    apply(
        &mut state,
        registration(&second, &slh_dsa_key, &Ed448PrivKey::generate().unwrap()),
    );

    let registered = &state.validators()[&second.account];
    assert!(registered.authenticated);
    assert_eq!(registered.slh_dsa_key, None);
    assert_eq!(registered.ed448_key, None);
    let first_record = &state.validators()[&first.account];
    assert_eq!(first_record.slh_dsa_key, Some(key_bytes(&slh_dsa_key)));
    assert_eq!(
        first_record.ed448_key,
        Some(ed448_key_bytes(&first_ed448_key))
    );
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&slh_dsa_key)])
    );
    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([ed448_key_bytes(&first_ed448_key)])
    );
}

/// As for a used SLH-DSA key: the first validator in L1 order keeps the key, and the second one's
/// SLH-DSA key stays unused.
#[test]
fn registration_with_a_used_ed448_key_registers_without_either_key() {
    let first = TestValidator::random();
    let second = TestValidator::random();
    let first_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&first, &first_slh_dsa_key, &ed448_key),
    );

    apply(
        &mut state,
        registration(&second, &SlhDsaPrivKey::generate().unwrap(), &ed448_key),
    );

    let registered = &state.validators()[&second.account];
    assert!(registered.authenticated);
    assert_eq!(registered.slh_dsa_key, None);
    assert_eq!(registered.ed448_key, None);
    let first_record = &state.validators()[&first.account];
    assert_eq!(
        first_record.slh_dsa_key,
        Some(key_bytes(&first_slh_dsa_key))
    );
    assert_eq!(first_record.ed448_key, Some(ed448_key_bytes(&ed448_key)));
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&first_slh_dsa_key)])
    );
    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([ed448_key_bytes(&ed448_key)])
    );
}

/// The Schnorr proof decides `authenticated` alone, as before the Ed448 key.
#[test]
fn registration_with_a_bad_schnorr_proof_keeps_both_post_quantum_keys() {
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    let mut event = registration(&validator, &slh_dsa_key, &ed448_key);
    event.schnorrSig = TestValidator::random().schnorr_sig;

    apply(&mut state, event);

    let registered = &state.validators()[&validator.account];
    assert!(!registered.authenticated);
    assert_eq!(registered.slh_dsa_key, Some(key_bytes(&slh_dsa_key)));
    assert_eq!(registered.ed448_key, Some(ed448_key_bytes(&ed448_key)));
}

/// The path of a validator registered before StakeTableV4: it keeps its BLS key and adds both
/// post-quantum keys. The keys it replaces later stay used, as on L1.
#[test]
fn slh_dsa_key_update_sets_and_replaces_both_keys() {
    let validator = TestValidator::random();
    let first_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let first_ed448_key = Ed448PrivKey::generate().unwrap();
    let second_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let second_ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&validator));
    let before = state.validators()[&validator.account].clone();

    apply(
        &mut state,
        slh_dsa_update(validator.account, &first_slh_dsa_key, &first_ed448_key),
    );

    let updated = &state.validators()[&validator.account];
    assert_eq!(updated.slh_dsa_key, Some(key_bytes(&first_slh_dsa_key)));
    assert_eq!(updated.ed448_key, Some(ed448_key_bytes(&first_ed448_key)));
    assert_eq!(updated.stake_table_key, before.stake_table_key);
    assert_eq!(updated.state_ver_key, before.state_ver_key);
    assert!(updated.authenticated);

    apply(
        &mut state,
        slh_dsa_update(validator.account, &second_slh_dsa_key, &second_ed448_key),
    );

    let updated = &state.validators()[&validator.account];
    assert_eq!(updated.slh_dsa_key, Some(key_bytes(&second_slh_dsa_key)));
    assert_eq!(updated.ed448_key, Some(ed448_key_bytes(&second_ed448_key)));
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([
            key_bytes(&first_slh_dsa_key),
            key_bytes(&second_slh_dsa_key)
        ])
    );
    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([
            ed448_key_bytes(&first_ed448_key),
            ed448_key_bytes(&second_ed448_key)
        ])
    );
}

/// The contract does not check the Ed448 proof, so any validator can emit this event.
#[test]
fn slh_dsa_key_update_with_a_bad_ed448_proof_is_skipped() {
    let validator = TestValidator::random();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(
            &validator,
            &SlhDsaPrivKey::generate().unwrap(),
            &Ed448PrivKey::generate().unwrap(),
        ),
    );
    let update = slh_dsa_key_update(validator.account, &SlhDsaPrivKey::generate().unwrap());

    for BadEd448Proof { case, key, proof } in bad_ed448_proofs(validator.account) {
        let err = skipped(
            &state,
            SlhDsaKeyUpdated {
                ed448VK: key,
                ed448Sig: proof,
                ..update.clone()
            },
        );
        assert!(
            matches!(err, ExpectedStakeTableError::InvalidKeyUpdateProof(_)),
            "{case}: {err}"
        );
    }
}

#[test]
fn slh_dsa_key_update_with_a_used_key_is_skipped() {
    let owner = TestValidator::random();
    let validator = TestValidator::random();
    let owner_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let owner_ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&owner, &owner_slh_dsa_key, &owner_ed448_key),
    );
    apply(&mut state, ValidatorRegisteredV3::from(&validator));

    let used_ed448_key = slh_dsa_update(
        validator.account,
        &SlhDsaPrivKey::generate().unwrap(),
        &owner_ed448_key,
    );
    let err = skipped(&state, used_ed448_key);
    assert!(
        matches!(err, ExpectedStakeTableError::Ed448KeyAlreadyUsed(_)),
        "{err}"
    );

    let used_slh_dsa_key = slh_dsa_update(
        validator.account,
        &owner_slh_dsa_key,
        &Ed448PrivKey::generate().unwrap(),
    );
    let err = skipped(&state, used_slh_dsa_key);
    assert!(
        matches!(err, ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_)),
        "{err}"
    );
}

#[test]
fn key_update_v4_replaces_the_schnorr_key_and_both_post_quantum_keys() {
    let validator = TestValidator::random();
    let new_keys = validator.randomize_keys();
    let old_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let old_ed448_key = Ed448PrivKey::generate().unwrap();
    let new_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let new_ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&validator, &old_slh_dsa_key, &old_ed448_key),
    );

    apply(
        &mut state,
        key_update(&new_keys, &new_slh_dsa_key, &new_ed448_key),
    );

    let updated = &state.validators()[&validator.account];
    assert_eq!(updated.state_ver_key, Some(schnorr_key(&new_keys)));
    assert_eq!(updated.slh_dsa_key, Some(key_bytes(&new_slh_dsa_key)));
    assert_eq!(updated.ed448_key, Some(ed448_key_bytes(&new_ed448_key)));
    assert!(updated.authenticated);
    assert_eq!(
        state.used_schnorr_keys(),
        &HashSet::from([schnorr_key(&validator), schnorr_key(&new_keys)])
    );
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&old_slh_dsa_key), key_bytes(&new_slh_dsa_key)])
    );
    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([
            ed448_key_bytes(&old_ed448_key),
            ed448_key_bytes(&new_ed448_key)
        ])
    );
}

/// The rotation is all or nothing: the Schnorr key does not change either.
#[test]
fn key_update_v4_with_a_bad_ed448_proof_is_skipped() {
    let validator = TestValidator::random();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(
            &validator,
            &SlhDsaPrivKey::generate().unwrap(),
            &Ed448PrivKey::generate().unwrap(),
        ),
    );
    let update = key_update_v4(
        &validator.randomize_keys(),
        &SlhDsaPrivKey::generate().unwrap(),
    );

    for BadEd448Proof { case, key, proof } in bad_ed448_proofs(validator.account) {
        let err = skipped(
            &state,
            ConsensusKeysUpdatedV4 {
                ed448VK: key,
                ed448Sig: proof,
                ..update.clone()
            },
        );
        assert!(
            matches!(err, ExpectedStakeTableError::InvalidKeyUpdateProof(_)),
            "{case}: {err}"
        );
    }
}

#[test]
fn key_update_v4_with_a_used_key_is_skipped() {
    let validator = TestValidator::random();
    let other = TestValidator::random();
    let new_keys = validator.randomize_keys();
    let other_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let other_ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(
            &validator,
            &SlhDsaPrivKey::generate().unwrap(),
            &Ed448PrivKey::generate().unwrap(),
        ),
    );
    apply(
        &mut state,
        registration(&other, &other_slh_dsa_key, &other_ed448_key),
    );

    let used_ed448_key = key_update(
        &new_keys,
        &SlhDsaPrivKey::generate().unwrap(),
        &other_ed448_key,
    );
    let err = skipped(&state, used_ed448_key);
    assert!(
        matches!(err, ExpectedStakeTableError::Ed448KeyAlreadyUsed(_)),
        "{err}"
    );

    let used_slh_dsa_key = key_update(
        &new_keys,
        &other_slh_dsa_key,
        &Ed448PrivKey::generate().unwrap(),
    );
    let err = skipped(&state, used_slh_dsa_key);
    assert!(
        matches!(err, ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_)),
        "{err}"
    );
}

/// The contract never frees a key, so neither does the state: the hash would differ from a node
/// that replayed the update.
#[test]
fn replaced_ed448_key_stays_used() {
    let validator = TestValidator::random();
    let other = TestValidator::random();
    let newcomer = TestValidator::random();
    let first_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let second_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let first_ed448_key = Ed448PrivKey::generate().unwrap();
    let second_ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&validator, &first_slh_dsa_key, &first_ed448_key),
    );
    apply(&mut state, ValidatorRegisteredV3::from(&other));
    apply(
        &mut state,
        slh_dsa_update(validator.account, &second_slh_dsa_key, &second_ed448_key),
    );

    let fresh_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let update = slh_dsa_update(other.account, &fresh_slh_dsa_key, &first_ed448_key);
    let err = skipped(&state, update);
    assert!(
        matches!(err, ExpectedStakeTableError::Ed448KeyAlreadyUsed(_)),
        "{err}"
    );
    let rotation = key_update(
        &validator.randomize_keys(),
        &fresh_slh_dsa_key,
        &first_ed448_key,
    );
    let err = skipped(&state, rotation);
    assert!(
        matches!(err, ExpectedStakeTableError::Ed448KeyAlreadyUsed(_)),
        "{err}"
    );

    apply(
        &mut state,
        registration(&newcomer, &fresh_slh_dsa_key, &first_ed448_key),
    );

    let registered = &state.validators()[&newcomer.account];
    assert_eq!(registered.slh_dsa_key, None);
    assert_eq!(registered.ed448_key, None);
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([
            key_bytes(&first_slh_dsa_key),
            key_bytes(&second_slh_dsa_key)
        ])
    );
    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([
            ed448_key_bytes(&first_ed448_key),
            ed448_key_bytes(&second_ed448_key)
        ])
    );
}

#[test]
fn ed448_key_of_an_exited_validator_stays_used() {
    let exited = TestValidator::random();
    let validator = TestValidator::random();
    let newcomer = TestValidator::random();
    let ed448_key = Ed448PrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&exited, &SlhDsaPrivKey::generate().unwrap(), &ed448_key),
    );
    apply(&mut state, ValidatorRegisteredV3::from(&validator));
    apply(
        &mut state,
        ValidatorExitV2 {
            validator: exited.account,
            unlocksAt: U256::MAX,
        },
    );

    assert_eq!(
        state.used_ed448_keys(),
        &HashSet::from([ed448_key_bytes(&ed448_key)])
    );
    let update = slh_dsa_update(
        validator.account,
        &SlhDsaPrivKey::generate().unwrap(),
        &ed448_key,
    );
    let err = skipped(&state, update);
    assert!(
        matches!(err, ExpectedStakeTableError::Ed448KeyAlreadyUsed(_)),
        "{err}"
    );

    apply(
        &mut state,
        registration(&newcomer, &SlhDsaPrivKey::generate().unwrap(), &ed448_key),
    );

    let registered = &state.validators()[&newcomer.account];
    assert_eq!(registered.slh_dsa_key, None);
    assert_eq!(registered.ed448_key, None);
}

/// `StakeTableState::new` keeps its parameters, so its callers build a state without Ed448 keys.
#[test]
fn state_built_without_ed448_keys_has_none() {
    assert!(StakeTableState::default().used_ed448_keys().is_empty());

    let state =
        with_used_slh_dsa_keys(&StakeTableState::default(), [SlhDsaKeyBytes::from([1; 32])]);

    assert!(state.used_ed448_keys().is_empty());
}

#[test]
fn with_used_ed448_keys_replaces_only_the_used_ed448_keys() {
    let state = state_with_every_set();
    let keys = HashSet::from([ed448(1), ed448(2)]);

    let replaced = state.clone().with_used_ed448_keys(keys.clone());

    assert_eq!(replaced.used_ed448_keys(), &keys);
    assert!(replaced.validators() == state.validators());
    assert_eq!(replaced.validator_exits(), state.validator_exits());
    assert_eq!(replaced.used_bls_keys(), state.used_bls_keys());
    assert_eq!(replaced.used_schnorr_keys(), state.used_schnorr_keys());
    assert_eq!(replaced.used_x25519_keys(), state.used_x25519_keys());
    assert_eq!(replaced.used_slh_dsa_keys(), state.used_slh_dsa_keys());

    let replaced_again = replaced.with_used_ed448_keys(HashSet::from([ed448(3)]));
    assert_eq!(replaced_again.used_ed448_keys(), &HashSet::from([ed448(3)]));

    let same = state
        .clone()
        .with_used_ed448_keys(state.used_ed448_keys().clone());
    assert!(same == state);
}

/// A state hashed or stored before the set existed keeps its hash and its bytes. The hash changes
/// with the first key, so that two nodes that disagree on the keys disagree on the hash.
#[test]
fn commitment_and_rlp_change_only_with_a_used_ed448_key() {
    let mut without_slh_dsa_keys = StakeTableState::default();
    apply(
        &mut without_slh_dsa_keys,
        ValidatorRegisteredV3::from(&TestValidator::random()),
    );
    let with_slh_dsa_key =
        with_used_slh_dsa_keys(&without_slh_dsa_keys, [SlhDsaKeyBytes::from([1; 32])]);

    for state in [without_slh_dsa_keys, with_slh_dsa_key] {
        let case = format!("{} used SLH-DSA keys", state.used_slh_dsa_keys().len());
        let without_keys = state.clone().with_used_ed448_keys(HashSet::new());
        assert_eq!(without_keys.commit(), state.commit(), "{case}");
        assert_eq!(encode(&without_keys), encode(&state), "{case}");

        let with_key = state
            .clone()
            .with_used_ed448_keys(HashSet::from([ed448(1)]));
        let with_other_key = state
            .clone()
            .with_used_ed448_keys(HashSet::from([ed448(2)]));
        let with_both = state
            .clone()
            .with_used_ed448_keys(HashSet::from([ed448(1), ed448(2)]));
        let states = [&state, &with_key, &with_other_key, &with_both];
        let commitments: HashSet<_> = states.iter().map(|s| s.commit()).collect();
        assert_eq!(commitments.len(), 4, "{case}");
        let encodings: HashSet<_> = states.iter().map(|s| encode(s)).collect();
        assert_eq!(encodings.len(), 4, "{case}");

        let keys: Vec<_> = (0..16).map(ed448).collect();
        let forward = state
            .clone()
            .with_used_ed448_keys(keys.iter().copied().collect());
        let backward = state
            .clone()
            .with_used_ed448_keys(keys.iter().rev().copied().collect());
        assert_eq!(forward.commit(), backward.commit(), "{case}");
        assert_eq!(encode(&forward), encode(&backward), "{case}");
    }
}

/// The hash and the bytes of the set are consensus rules from the first StakeTableV4 event on: the
/// keys in order after the SLH-DSA keys, each length-prefixed in the hash and a 57-byte string in
/// the RLP.
#[test]
fn commitment_and_rlp_of_the_used_ed448_keys_are_pinned() {
    let ed448_only =
        StakeTableState::default().with_used_ed448_keys(HashSet::from([ed448(2), ed448(1)]));
    let expected: Commitment<StakeTableState> = RawCommitmentBuilder::new("STAKE_TABLE")
        .constant_str("used_bls_keys")
        .constant_str("used_schnorr_keys")
        .constant_str("used_ed448_keys")
        .var_size_bytes(&[1; 57])
        .var_size_bytes(&[2; 57])
        .constant_str("validator_exits")
        .finalize();
    assert_eq!(ed448_only.commit(), expected);
    // Five empty lists, the empty string in place of the SLH-DSA keys, then the list of the two
    // Ed448 keys.
    assert_eq!(
        alloy::hex::encode(encode(&ed448_only)),
        format!(
            "f87ec0c0c0c0c080f876b839{}b839{}",
            "01".repeat(57),
            "02".repeat(57)
        )
    );

    let both = with_used_slh_dsa_keys(&StakeTableState::default(), [SlhDsaKeyBytes::from([1; 32])])
        .with_used_ed448_keys(HashSet::from([ed448(3)]));
    let expected: Commitment<StakeTableState> = RawCommitmentBuilder::new("STAKE_TABLE")
        .constant_str("used_bls_keys")
        .constant_str("used_schnorr_keys")
        .constant_str("used_slh_dsa_keys")
        .var_size_bytes(&[1; 32])
        .constant_str("used_ed448_keys")
        .var_size_bytes(&[3; 57])
        .constant_str("validator_exits")
        .finalize();
    assert_eq!(both.commit(), expected);
    // Five empty lists, the list of the SLH-DSA key, then the list of the Ed448 key.
    assert_eq!(
        alloy::hex::encode(encode(&both)),
        format!(
            "f864c0c0c0c0c0e1a0{}f83bb839{}",
            "01".repeat(32),
            "03".repeat(57)
        )
    );
}

#[test]
fn rlp_round_trips_the_used_ed448_keys() {
    let validator = TestValidator::random();
    let mut from_events = StakeTableState::default();
    apply(
        &mut from_events,
        registration(
            &validator,
            &SlhDsaPrivKey::generate().unwrap(),
            &Ed448PrivKey::generate().unwrap(),
        ),
    );
    apply(
        &mut from_events,
        slh_dsa_update(
            validator.account,
            &SlhDsaPrivKey::generate().unwrap(),
            &Ed448PrivKey::generate().unwrap(),
        ),
    );
    assert_eq!(from_events.used_ed448_keys().len(), 2);
    // No SLH-DSA keys: their field is a placeholder.
    let ed448_only = StakeTableState::default().with_used_ed448_keys(HashSet::from([ed448(1)]));

    for state in [from_events, ed448_only] {
        let decoded = decode(&encode(&state));

        assert!(decoded == state);
        assert_eq!(decoded.used_ed448_keys(), state.used_ed448_keys());
        assert_eq!(decoded.used_slh_dsa_keys(), state.used_slh_dsa_keys());
        assert_eq!(decoded.commit(), state.commit());
        assert_eq!(encode(&decoded), encode(&state));
    }
}

/// The state the reference tests pin was encoded before the set existed.
#[test]
fn rlp_without_used_ed448_keys_is_the_reference_rlp() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../data/insta_snapshots")
        .join("espresso_types__reference_tests__stake_table_state.snap.bin");
    let reference = std::fs::read(&path).unwrap_or_else(|err| panic!("reading {path:?}: {err}"));

    let state = decode(&reference);

    assert!(state.used_ed448_keys().is_empty());
    assert_eq!(encode(&state), reference);
}

/// One state has one encoding: an empty set is left out, not written as an empty list.
#[test]
fn rlp_rejects_an_empty_list_of_used_ed448_keys() {
    let mut without_slh_dsa_keys = StakeTableState::default();
    apply(
        &mut without_slh_dsa_keys,
        ValidatorRegisteredV3::from(&TestValidator::random()),
    );
    let with_slh_dsa_key =
        with_used_slh_dsa_keys(&without_slh_dsa_keys, [SlhDsaKeyBytes::from([1; 32])]);

    for state in [without_slh_dsa_keys, with_slh_dsa_key] {
        let case = format!("{} used SLH-DSA keys", state.used_slh_dsa_keys().len());
        // Without SLH-DSA keys, the empty string stands in for them.
        let placeholder: &[u8] = if state.used_slh_dsa_keys().is_empty() {
            &[alloy_rlp::EMPTY_STRING_CODE]
        } else {
            &[]
        };
        // A list of one 57-byte string.
        let one_key = [&[0xf8, 0x3b, 0xb8, 0x39][..], &[7; 57]].concat();

        // The same bytes with one key are the state with that key...
        let with_one_key = append_fields(&encode(&state), &[placeholder, &one_key[..]].concat());
        assert!(
            decode(&with_one_key)
                == state
                    .clone()
                    .with_used_ed448_keys(HashSet::from([ed448(7)])),
            "{case}"
        );

        // ...and with no key they are no state.
        let with_empty_list = append_fields(
            &encode(&state),
            &[placeholder, &[alloy_rlp::EMPTY_LIST_CODE]].concat(),
        );
        assert!(
            StakeTableState::decode(&mut &with_empty_list[..]).is_err(),
            "{case}"
        );
    }
}

/// A light client that stored the state, restarted and applied the events after it, and a node
/// that never stopped, agree on the state and its hash. Later events depend on the used Ed448
/// keys before the restart, so a state stored without them would not agree.
#[test]
fn restarted_state_agrees_with_a_state_that_never_stopped() {
    let old = TestValidator::random();
    let first = TestValidator::random();
    let second = TestValidator::random();
    let first_ed448_key = Ed448PrivKey::generate().unwrap();
    let second_ed448_key = Ed448PrivKey::generate().unwrap();
    let rotated_ed448_key = Ed448PrivKey::generate().unwrap();
    let events: Vec<StakeTableEvent> = vec![
        ValidatorRegisteredV3::from(&old).into(),
        registration(
            &first,
            &SlhDsaPrivKey::generate().unwrap(),
            &first_ed448_key,
        )
        .into(),
        slh_dsa_update(
            old.account,
            &SlhDsaPrivKey::generate().unwrap(),
            &second_ed448_key,
        )
        .into(),
        key_update(
            &first.randomize_keys(),
            &SlhDsaPrivKey::generate().unwrap(),
            &rotated_ed448_key,
        )
        .into(),
        // Registers without keys: the Ed448 key was replaced, and stays used.
        registration(
            &second,
            &SlhDsaPrivKey::generate().unwrap(),
            &first_ed448_key,
        )
        .into(),
        // Skipped: the Ed448 key is used.
        slh_dsa_update(
            second.account,
            &SlhDsaPrivKey::generate().unwrap(),
            &second_ed448_key,
        )
        .into(),
    ];

    let mut never_stopped = StakeTableState::default();
    replay(&mut never_stopped, &events);
    assert_eq!(
        never_stopped.used_ed448_keys(),
        &HashSet::from([
            ed448_key_bytes(&first_ed448_key),
            ed448_key_bytes(&second_ed448_key),
            ed448_key_bytes(&rotated_ed448_key),
        ])
    );
    assert_eq!(never_stopped.validators()[&second.account].ed448_key, None);

    for restart_at in 0..=events.len() {
        let mut before_restart = StakeTableState::default();
        replay(&mut before_restart, &events[..restart_at]);

        let mut restarted = decode(&encode(&before_restart));
        replay(&mut restarted, &events[restart_at..]);

        assert_eq!(
            restarted.commit(),
            never_stopped.commit(),
            "restart after {restart_at} events"
        );
        assert!(
            restarted == never_stopped,
            "restart after {restart_at} events"
        );
    }
}

/// Ed448 key and proof fields that fail for an account, and what is wrong with them.
struct BadEd448Proof {
    case: &'static str,
    key: Bytes,
    proof: Bytes,
}

/// Ed448 key and proof fields whose proof fails for `account`, each in another way.
fn bad_ed448_proofs(account: Address) -> Vec<BadEd448Proof> {
    let key = Ed448PrivKey::generate().unwrap();
    let valid_proof = ed448_proof(&key, account);
    vec![
        BadEd448Proof {
            case: "signature by another key",
            key: ed448_vk(&key),
            proof: ed448_proof(&Ed448PrivKey::generate().unwrap(), account),
        },
        BadEd448Proof {
            case: "signature of another address",
            key: ed448_vk(&key),
            proof: ed448_proof(&key, Address::random()),
        },
        BadEd448Proof {
            case: "key of 56 bytes",
            key: Bytes::copy_from_slice(&ed448_vk(&key)[..56]),
            proof: valid_proof.clone(),
        },
        BadEd448Proof {
            case: "signature of 113 bytes",
            key: ed448_vk(&key),
            proof: Bytes::copy_from_slice(&valid_proof[..113]),
        },
    ]
}

/// The registration of `validator` through StakeTableV4, with both post-quantum keys and valid
/// proofs of them.
fn registration(
    validator: &TestValidator,
    slh_dsa_key: &SlhDsaPrivKey,
    ed448_key: &Ed448PrivKey,
) -> ValidatorRegisteredV4 {
    ValidatorRegisteredV4 {
        ed448VK: ed448_vk(ed448_key),
        ed448Sig: ed448_proof(ed448_key, validator.account),
        ..register_v4(validator, slh_dsa_key)
    }
}

/// An update of both post-quantum keys of `account`, with valid proofs of them.
fn slh_dsa_update(
    account: Address,
    slh_dsa_key: &SlhDsaPrivKey,
    ed448_key: &Ed448PrivKey,
) -> SlhDsaKeyUpdated {
    SlhDsaKeyUpdated {
        ed448VK: ed448_vk(ed448_key),
        ed448Sig: ed448_proof(ed448_key, account),
        ..slh_dsa_key_update(account, slh_dsa_key)
    }
}

/// A rotation to the Schnorr key of `validator` and to both post-quantum keys, with valid proofs.
fn key_update(
    validator: &TestValidator,
    slh_dsa_key: &SlhDsaPrivKey,
    ed448_key: &Ed448PrivKey,
) -> ConsensusKeysUpdatedV4 {
    ConsensusKeysUpdatedV4 {
        ed448VK: ed448_vk(ed448_key),
        ed448Sig: ed448_proof(ed448_key, validator.account),
        ..key_update_v4(validator, slh_dsa_key)
    }
}

/// The Ed448 key as an event carries it.
fn ed448_vk(key: &Ed448PrivKey) -> Bytes {
    Bytes::copy_from_slice(key.public_key().as_bytes())
}

/// The proof of possession of `key` by `account`, as an event carries it.
fn ed448_proof(key: &Ed448PrivKey, account: Address) -> Bytes {
    Bytes::copy_from_slice(sign_address_ed448(key, account).unwrap().as_bytes())
}

/// The Ed448 key as a validator record and the used keys hold it.
fn ed448_key_bytes(key: &Ed448PrivKey) -> Ed448KeyBytes {
    Ed448KeyBytes::try_from(key.public_key().as_bytes()).unwrap()
}

/// An Ed448 key whose 57 bytes all are `byte`.
fn ed448(byte: u8) -> Ed448KeyBytes {
    Ed448KeyBytes::from([byte; 57])
}

/// A state with a validator, an exit, and a key in every set of used keys.
fn state_with_every_set() -> StakeTableState {
    let v4 = TestValidator::random();
    let exited = TestValidator::random();
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&exited));
    apply(
        &mut state,
        registration(
            &v4,
            &SlhDsaPrivKey::generate().unwrap(),
            &Ed448PrivKey::generate().unwrap(),
        ),
    );
    apply(
        &mut state,
        ValidatorExitV2 {
            validator: exited.account,
            unlocksAt: U256::MAX,
        },
    );
    assert!(!state.used_bls_keys().is_empty());
    assert!(!state.used_slh_dsa_keys().is_empty());
    assert!(!state.validator_exits().is_empty());
    state
}

/// Why the state skips `event`, after checking that it is left as it was.
#[track_caller]
fn skipped(state: &StakeTableState, event: impl Into<StakeTableEvent>) -> ExpectedStakeTableError {
    let mut after = state.clone();
    let result = after.apply_event(event.into());
    assert_eq!(after.commit(), state.commit(), "the state changed");
    assert_eq!(encode(&after), encode(state), "the state changed");
    assert!(after == *state, "the state changed");
    match result {
        Ok(Ok(())) => panic!("the event was applied"),
        Ok(Err(err)) => err,
        Err(err) => panic!("the event was fatal: {err}"),
    }
}

#[track_caller]
fn apply(state: &mut StakeTableState, event: impl Into<StakeTableEvent>) {
    state.apply_event(event.into()).unwrap().unwrap();
}

/// Apply `events`, which may skip some of them. A fatal error fails the test.
#[track_caller]
fn replay(state: &mut StakeTableState, events: &[StakeTableEvent]) {
    for event in events {
        if let Err(err) = state.apply_event(event.clone()).unwrap() {
            tracing::debug!(%err, "event skipped");
        }
    }
}

fn schnorr_key(validator: &TestValidator) -> StateVerKey {
    StateVerKey::try_from(validator.schnorr_vk).unwrap()
}

/// `state` with `keys` as its used SLH-DSA keys, built as callers of `StakeTableState::new` do.
fn with_used_slh_dsa_keys(
    state: &StakeTableState,
    keys: impl IntoIterator<Item = SlhDsaKeyBytes>,
) -> StakeTableState {
    StakeTableState::new(
        state.validators().clone(),
        state.validator_exits().clone(),
        state.used_bls_keys().clone(),
        state.used_schnorr_keys().clone(),
        state.used_x25519_keys().clone(),
        keys.into_iter().collect(),
    )
}

/// `rlp`, the RLP list of a state, with the RLP items `fields` appended to the list.
fn append_fields(rlp: &[u8], fields: &[u8]) -> Vec<u8> {
    let mut payload = rlp;
    let header = alloy_rlp::Header::decode(&mut payload).unwrap();
    assert!(header.list);
    let mut bytes = vec![];
    alloy_rlp::Header {
        list: true,
        payload_length: header.payload_length + fields.len(),
    }
    .encode(&mut bytes);
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(fields);
    bytes
}

fn encode(state: &StakeTableState) -> Vec<u8> {
    let mut bytes = vec![];
    state.encode(&mut bytes);
    bytes
}

#[track_caller]
fn decode(bytes: &[u8]) -> StakeTableState {
    let mut buf = bytes;
    let state = StakeTableState::decode(&mut buf).unwrap();
    assert!(buf.is_empty(), "{} bytes left after decoding", buf.len());
    state
}
