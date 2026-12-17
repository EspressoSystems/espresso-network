//! The StakeTableV4 events applied to the stake table state: a registration with an SLH-DSA key
//! and no BLS key, an update of the SLH-DSA key, and a rotation of the Schnorr key and the
//! SLH-DSA key together.
//!
//! An event that is not applied must leave the state as it was, so every rejection is checked
//! against the bytes and the hash of the state before it.

use std::collections::HashSet;

use alloy::primitives::{Address, Bytes, FixedBytes, U256};
use alloy_rlp::{Decodable, Encodable};
use committable::Committable;
use espresso_types::{
    StakeTableState, ValidatorSet,
    testing::TestValidator,
    v0_3::{ExpectedStakeTableError, StakeTableError, StakeTableEvent},
};
use hotshot_contract_adapter::{
    sol_types::{
        EdOnBN254PointSol,
        StakeTableV3::{Delegated, ValidatorExitV2, ValidatorRegisteredV3},
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    },
    stake_table::{SlhDsaKeyBytes, StateSignatureSol, sign_address_schnorr, sign_address_slh_dsa},
};
use hotshot_types::{
    light_client::{StateKeyPair, StateVerKey},
    slh_dsa::SlhDsaPrivKey,
};
use versions::{EPOCH_VERSION, NEW_PROTOCOL_VERSION, SLH_DSA_VERSION};

#[test]
fn registration_sets_the_schnorr_and_slh_dsa_keys_and_no_bls_key() {
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();

    apply(&mut state, registration(&validator, &slh_dsa_key));

    let registered = &state.validators()[&validator.account];
    assert_eq!(registered.stake_table_key, None);
    assert_eq!(registered.state_ver_key, Some(schnorr_key(&validator)));
    assert_eq!(registered.slh_dsa_key, Some(key_bytes(&slh_dsa_key)));
    assert!(registered.authenticated);
    assert!(registered.x25519_key.is_some());
    assert!(registered.p2p_addr.is_some());
    assert_eq!(registered.commission, validator.commission);
    assert_eq!(registered.stake, U256::ZERO);

    assert!(state.used_bls_keys().is_empty());
    assert_eq!(
        state.used_schnorr_keys(),
        &HashSet::from([schnorr_key(&validator)])
    );
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&slh_dsa_key)])
    );
    assert_eq!(state.used_x25519_keys().len(), 1);
}

/// The contract checks only the length of the proof, and later events name the account, so the
/// registration stands. The contract has marked the key used, so the validator sets another one
/// with `updateSlhDsaKey`.
#[test]
fn registration_with_a_bad_slh_dsa_proof_registers_without_the_key() {
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();

    let another_key = SlhDsaPrivKey::generate().unwrap();
    let mut event = registration(&validator, &slh_dsa_key);
    event.slhDsaSig = proof(&SlhDsaPrivKey::generate().unwrap(), validator.account);
    apply(&mut state, event);

    let registered = &state.validators()[&validator.account];
    assert_eq!(registered.slh_dsa_key, None);
    assert_eq!(registered.state_ver_key, Some(schnorr_key(&validator)));
    assert!(registered.authenticated);
    assert!(state.used_slh_dsa_keys().is_empty());

    apply(&mut state, slh_dsa_update(validator.account, &another_key));

    let registered = &state.validators()[&validator.account];
    assert_eq!(registered.slh_dsa_key, Some(key_bytes(&another_key)));
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&another_key)])
    );
}

/// The first validator in L1 order keeps the key. The contract rejects a repeated key today, and
/// a contract that stops doing so must not stop the nodes.
#[test]
fn registration_with_a_used_slh_dsa_key_registers_without_the_key() {
    let first = TestValidator::random();
    let second = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(&mut state, registration(&first, &slh_dsa_key));

    apply(&mut state, registration(&second, &slh_dsa_key));

    let registered = &state.validators()[&second.account];
    assert_eq!(registered.slh_dsa_key, None);
    assert!(registered.authenticated);
    assert_eq!(
        state.validators()[&first.account].slh_dsa_key,
        Some(key_bytes(&slh_dsa_key))
    );
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&slh_dsa_key)])
    );
}

/// As for `ValidatorRegisteredV3`: the validator is registered, unauthenticated.
#[test]
fn registration_with_a_bad_schnorr_proof_is_unauthenticated() {
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();

    let mut event = registration(&validator, &slh_dsa_key);
    event.schnorrSig = TestValidator::random().schnorr_sig;
    apply(&mut state, event);

    let registered = &state.validators()[&validator.account];
    assert!(!registered.authenticated);
    assert_eq!(registered.state_ver_key, Some(schnorr_key(&validator)));
    assert_eq!(registered.slh_dsa_key, Some(key_bytes(&slh_dsa_key)));
}

/// As for `ValidatorRegisteredV3`: the validator is registered without the Schnorr key.
#[test]
fn registration_with_a_used_schnorr_key_is_unauthenticated() {
    let schnorr = StateKeyPair::generate();
    let first = with_schnorr_key(TestValidator::random(), &schnorr);
    let second = with_schnorr_key(TestValidator::random(), &schnorr);
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&first, &SlhDsaPrivKey::generate().unwrap()),
    );

    apply(
        &mut state,
        registration(&second, &SlhDsaPrivKey::generate().unwrap()),
    );

    let registered = &state.validators()[&second.account];
    assert!(!registered.authenticated);
    assert_eq!(registered.state_ver_key, None);
    assert!(registered.slh_dsa_key.is_some());
    assert_eq!(state.used_schnorr_keys().len(), 1);
    assert_eq!(state.used_slh_dsa_keys().len(), 2);
}

#[test]
fn rejected_registration_leaves_the_state_unchanged() {
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let exited = TestValidator::random();
    let mut state = StakeTableState::default();
    apply(&mut state, registration(&validator, &slh_dsa_key));
    apply(
        &mut state,
        registration(&exited, &SlhDsaPrivKey::generate().unwrap()),
    );
    apply(
        &mut state,
        ValidatorExitV2 {
            validator: exited.account,
            unlocksAt: U256::MAX,
        },
    );

    let again = registration(&validator, &SlhDsaPrivKey::generate().unwrap());
    assert!(matches!(
        rejected(&state, again),
        Rejected::Fatal(StakeTableError::AlreadyRegistered(_))
    ));

    let after_exit = registration(&exited, &SlhDsaPrivKey::generate().unwrap());
    assert!(matches!(
        rejected(&state, after_exit),
        Rejected::Fatal(StakeTableError::ValidatorAlreadyExited(_))
    ));

    let used_x25519_key = registration(
        &TestValidator::random().with_x25519_key(validator.x25519_key),
        &SlhDsaPrivKey::generate().unwrap(),
    );
    assert!(matches!(
        rejected(&state, used_x25519_key),
        Rejected::Fatal(StakeTableError::X25519KeyAlreadyUsed(_))
    ));
}

/// The path of a validator registered before StakeTableV4: it keeps its BLS key and adds an
/// SLH-DSA key. The key it replaces later stays used, as on L1.
#[test]
fn slh_dsa_key_update_sets_and_replaces_the_key() {
    let validator = TestValidator::random();
    let first_key = SlhDsaPrivKey::generate().unwrap();
    let second_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&validator));
    let before = state.validators()[&validator.account].clone();

    apply(&mut state, slh_dsa_update(validator.account, &first_key));

    let updated = &state.validators()[&validator.account];
    assert_eq!(updated.slh_dsa_key, Some(key_bytes(&first_key)));
    assert_eq!(updated.stake_table_key, before.stake_table_key);
    assert_eq!(updated.state_ver_key, before.state_ver_key);
    assert!(updated.authenticated);

    apply(&mut state, slh_dsa_update(validator.account, &second_key));

    assert_eq!(
        state.validators()[&validator.account].slh_dsa_key,
        Some(key_bytes(&second_key))
    );
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&first_key), key_bytes(&second_key)])
    );
    assert!(matches!(
        rejected(&state, slh_dsa_update(validator.account, &first_key)),
        Rejected::Skipped(ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_))
    ));
}

/// The contract never frees a key, so neither does the state: the hash would differ from a node
/// that replayed the exit.
#[test]
fn slh_dsa_key_of_an_exited_validator_stays_used() {
    let exited = TestValidator::random();
    let validator = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(&mut state, registration(&exited, &slh_dsa_key));
    apply(&mut state, ValidatorRegisteredV3::from(&validator));
    apply(
        &mut state,
        ValidatorExitV2 {
            validator: exited.account,
            unlocksAt: U256::MAX,
        },
    );

    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&slh_dsa_key)])
    );
    assert!(matches!(
        rejected(&state, slh_dsa_update(validator.account, &slh_dsa_key)),
        Rejected::Skipped(ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_))
    ));
}

#[test]
fn rejected_slh_dsa_key_update_leaves_the_state_unchanged() {
    let validator = TestValidator::random();
    let other = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let new_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    apply(&mut state, registration(&validator, &slh_dsa_key));
    apply(&mut state, ValidatorRegisteredV3::from(&other));

    let unknown_validator = slh_dsa_update(Address::random(), &new_key);
    assert!(matches!(
        rejected(&state, unknown_validator),
        Rejected::Fatal(StakeTableError::ValidatorNotFound(_))
    ));

    let key_of_another_validator = slh_dsa_update(other.account, &slh_dsa_key);
    assert!(matches!(
        rejected(&state, key_of_another_validator),
        Rejected::Skipped(ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_))
    ));

    // The contract does not check the proof, so any validator can emit this event.
    let mut bad_proof = slh_dsa_update(validator.account, &new_key);
    bad_proof.slhDsaSig = proof(&new_key, other.account);
    assert!(matches!(
        rejected(&state, bad_proof),
        Rejected::Skipped(ExpectedStakeTableError::InvalidKeyUpdateProof(_))
    ));
}

#[test]
fn key_update_v4_replaces_both_keys() {
    let validator = TestValidator::random();
    let old_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let new_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let new_keys = validator.randomize_keys();
    let mut state = StakeTableState::default();
    // Unauthenticated, so the test also covers that a rotation with valid proofs authenticates.
    let mut event = registration(&validator, &old_slh_dsa_key);
    event.schnorrSig = TestValidator::random().schnorr_sig;
    apply(&mut state, event);
    assert!(!state.validators()[&validator.account].authenticated);

    apply(&mut state, key_update(&new_keys, &new_slh_dsa_key));

    let updated = &state.validators()[&validator.account];
    assert_eq!(updated.state_ver_key, Some(schnorr_key(&new_keys)));
    assert_eq!(updated.slh_dsa_key, Some(key_bytes(&new_slh_dsa_key)));
    assert_eq!(updated.stake_table_key, None);
    assert!(updated.authenticated);
    assert_eq!(
        state.used_schnorr_keys(),
        &HashSet::from([schnorr_key(&validator), schnorr_key(&new_keys)])
    );
    assert_eq!(
        state.used_slh_dsa_keys(),
        &HashSet::from([key_bytes(&old_slh_dsa_key), key_bytes(&new_slh_dsa_key)])
    );
}

/// `updateConsensusKeysV2` reverts on StakeTableV4, so this rotation is the only way back for a
/// validator of an older contract whose Schnorr proof failed. Its BLS proof was checked on L1.
#[test]
fn key_update_v4_authenticates_a_validator_with_a_bls_key() {
    let validator = TestValidator::random();
    let new_keys = validator.randomize_keys();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let mut state = StakeTableState::default();
    let mut event = ValidatorRegisteredV3::from(&validator);
    event.schnorrSig = TestValidator::random().schnorr_sig;
    apply(&mut state, event);
    let before = state.validators()[&validator.account].clone();
    assert!(before.stake_table_key.is_some());
    assert!(!before.authenticated);

    apply(&mut state, key_update(&new_keys, &slh_dsa_key));

    let updated = &state.validators()[&validator.account];
    assert!(updated.authenticated);
    assert_eq!(updated.stake_table_key, before.stake_table_key);
    assert_eq!(updated.state_ver_key, Some(schnorr_key(&new_keys)));
    assert_eq!(updated.slh_dsa_key, Some(key_bytes(&slh_dsa_key)));
}

/// The rotation is all or nothing: neither key changes unless both proofs verify.
#[test]
fn rejected_key_update_v4_leaves_the_state_unchanged() {
    let validator = TestValidator::random();
    let other = TestValidator::random();
    let slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let new_slh_dsa_key = SlhDsaPrivKey::generate().unwrap();
    let new_keys = validator.randomize_keys();
    let mut state = StakeTableState::default();
    apply(&mut state, registration(&validator, &slh_dsa_key));
    apply(&mut state, ValidatorRegisteredV3::from(&other));

    let mut bad_slh_dsa_proof = key_update(&new_keys, &new_slh_dsa_key);
    bad_slh_dsa_proof.slhDsaSig = proof(&new_slh_dsa_key, other.account);
    assert!(matches!(
        rejected(&state, bad_slh_dsa_proof),
        Rejected::Skipped(ExpectedStakeTableError::InvalidKeyUpdateProof(_))
    ));

    let mut bad_schnorr_proof = key_update(&new_keys, &new_slh_dsa_key);
    bad_schnorr_proof.schnorrSig = other.schnorr_sig.clone();
    assert!(matches!(
        rejected(&state, bad_schnorr_proof),
        Rejected::Skipped(ExpectedStakeTableError::InvalidKeyUpdateProof(_))
    ));

    let unknown_validator = key_update(&TestValidator::random(), &new_slh_dsa_key);
    assert!(matches!(
        rejected(&state, unknown_validator),
        Rejected::Fatal(StakeTableError::ValidatorNotFound(_))
    ));

    let used_slh_dsa_key = key_update(&new_keys, &slh_dsa_key);
    assert!(matches!(
        rejected(&state, used_slh_dsa_key),
        Rejected::Skipped(ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_))
    ));

    // As for `ConsensusKeysUpdatedV2`: a used or unparsable Schnorr key skips the event.
    let used_schnorr_key = key_update(&validator, &new_slh_dsa_key);
    assert!(matches!(
        rejected(&state, used_schnorr_key),
        Rejected::Skipped(ExpectedStakeTableError::SchnorrKeyAlreadyUsed(_))
    ));

    let mut unparsable_schnorr_key = key_update(&new_keys, &new_slh_dsa_key);
    unparsable_schnorr_key.schnorrVK = EdOnBN254PointSol {
        x: U256::from(1),
        y: U256::from(1),
    }
    .into();
    assert!(matches!(
        rejected(&state, unparsable_schnorr_key),
        Rejected::Skipped(ExpectedStakeTableError::InvalidSchnorrKey)
    ));
}

/// A validator without a BLS key takes delegations. It is in no active set below
/// `SLH_DSA_VERSION`, where an active set needs a BLS key, and in the active set from that
/// version on. A validator registered before StakeTableV4 is eligible at `SLH_DSA_VERSION` once
/// it sets its SLH-DSA key.
#[test]
fn validator_without_bls_key_is_active_only_from_the_slh_dsa_version() {
    let v4_only = TestValidator::random();
    let upgraded = TestValidator::random();
    let delegator = Address::random();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&v4_only, &SlhDsaPrivKey::generate().unwrap()),
    );
    apply(&mut state, ValidatorRegisteredV3::from(&upgraded));
    for validator in [v4_only.account, upgraded.account] {
        apply(
            &mut state,
            Delegated {
                delegator,
                validator,
                amount: U256::from(1000),
            },
        );
    }
    assert_eq!(state.validators()[&v4_only.account].stake, U256::from(1000));

    for version in [EPOCH_VERSION, NEW_PROTOCOL_VERSION] {
        assert_eq!(active(&state, version), Some(vec![upgraded.account]));
    }
    assert_eq!(active(&state, SLH_DSA_VERSION), Some(vec![v4_only.account]));

    apply(
        &mut state,
        slh_dsa_update(upgraded.account, &SlhDsaPrivKey::generate().unwrap()),
    );

    for version in [EPOCH_VERSION, NEW_PROTOCOL_VERSION] {
        assert_eq!(active(&state, version), Some(vec![upgraded.account]));
    }
    let mut both = vec![v4_only.account, upgraded.account];
    both.sort();
    assert_eq!(active(&state, SLH_DSA_VERSION), Some(both));
}

/// A state hashed or stored before the set existed keeps its hash and its bytes. The hash
/// changes with the first key, so that two nodes that disagree on the keys disagree on the hash.
#[test]
fn commitment_and_rlp_change_only_with_a_used_slh_dsa_key() {
    let validator = TestValidator::random();
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&validator));
    let without_keys = with_used_slh_dsa_keys(&state, []);
    assert_eq!(without_keys.commit(), state.commit());
    assert_eq!(encode(&without_keys), encode(&state));

    let key = SlhDsaKeyBytes::from([1; 32]);
    let other_key = SlhDsaKeyBytes::from([2; 32]);
    let with_key = with_used_slh_dsa_keys(&state, [key]);
    let with_other_key = with_used_slh_dsa_keys(&state, [other_key]);
    let with_both = with_used_slh_dsa_keys(&state, [key, other_key]);
    let commitments = HashSet::from([
        state.commit(),
        with_key.commit(),
        with_other_key.commit(),
        with_both.commit(),
    ]);
    assert_eq!(commitments.len(), 4);
    assert_eq!(
        with_both.commit(),
        with_used_slh_dsa_keys(&state, [other_key, key]).commit()
    );

    apply(
        &mut state,
        slh_dsa_update(validator.account, &SlhDsaPrivKey::generate().unwrap()),
    );
    assert_ne!(state.commit(), without_keys.commit());
}

/// The hash and the bytes of the set are consensus rules from the first StakeTableV4 event on:
/// the keys in order, each length-prefixed in the hash and a 32-byte string in the RLP.
#[test]
fn commitment_and_rlp_of_the_used_slh_dsa_keys_are_pinned() {
    let keys = [[2; 32], [1; 32]].map(SlhDsaKeyBytes::from);
    let state = with_used_slh_dsa_keys(&StakeTableState::default(), keys);

    assert_eq!(
        state.commit().to_string(),
        "STAKE_TABLE~Gey_1KdG1fgds-kN8GnAi-Svztrt3v2xonjqqIA-x2HD"
    );
    // Five empty lists, then the list of the two keys.
    assert_eq!(
        alloy::hex::encode(encode(&state)),
        concat!(
            "f849c0c0c0c0c0f842",
            "a00101010101010101010101010101010101010101010101010101010101010101",
            "a00202020202020202020202020202020202020202020202020202020202020202",
        )
    );
}

#[test]
fn rlp_round_trips_the_used_slh_dsa_keys() {
    let validator = TestValidator::random();
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        registration(&validator, &SlhDsaPrivKey::generate().unwrap()),
    );
    apply(
        &mut state,
        slh_dsa_update(validator.account, &SlhDsaPrivKey::generate().unwrap()),
    );
    assert_eq!(state.used_slh_dsa_keys().len(), 2);

    let decoded = StakeTableState::decode(&mut &encode(&state)[..]).unwrap();

    assert_eq!(decoded, state);
    assert_eq!(decoded.commit(), state.commit());
    assert_eq!(encode(&decoded), encode(&state));
}

/// The state the reference tests pin was encoded before the set existed.
#[test]
fn rlp_without_used_slh_dsa_keys_is_the_reference_rlp() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../data/insta_snapshots")
        .join("espresso_types__reference_tests__stake_table_state.snap.bin");
    let reference = std::fs::read(&path).unwrap_or_else(|err| panic!("reading {path:?}: {err}"));

    let state = StakeTableState::decode(&mut &reference[..]).unwrap();

    assert!(state.used_slh_dsa_keys().is_empty());
    assert_eq!(encode(&state), reference);
}

/// One state has one encoding: an empty set is left out, not written as an empty list.
#[test]
fn rlp_rejects_an_empty_list_of_used_slh_dsa_keys() {
    let mut state = StakeTableState::default();
    apply(
        &mut state,
        ValidatorRegisteredV3::from(&TestValidator::random()),
    );
    let bytes = encode(&state);
    let mut payload = &bytes[..];
    let header = alloy_rlp::Header::decode(&mut payload).unwrap();

    let mut with_empty_list = vec![];
    alloy_rlp::Header {
        list: true,
        payload_length: header.payload_length + 1,
    }
    .encode(&mut with_empty_list);
    with_empty_list.extend_from_slice(payload);
    with_empty_list.push(alloy_rlp::EMPTY_LIST_CODE);

    StakeTableState::decode(&mut &with_empty_list[..]).unwrap_err();
}

/// Stored events and the events the light client fetches are this JSON. A release that does not
/// know a variant fails on it, so the names and the fields must not change.
#[test]
fn json_of_the_v4_events_is_pinned() {
    let account = Address::repeat_byte(0x11);
    let schnorr_vk = EdOnBN254PointSol {
        x: U256::from(1),
        y: U256::from(2),
    };
    let events = [
        (
            StakeTableEvent::RegisterV4(ValidatorRegisteredV4 {
                account,
                schnorrVK: schnorr_vk.into(),
                commission: 250,
                schnorrSig: Bytes::from_static(&[0xaa, 0xbb]),
                metadataUri: "https://example.com".to_string(),
                x25519Key: FixedBytes([0x22; 32]),
                p2pAddr: "localhost:8080".to_string(),
                slhDsaVK: FixedBytes([0x33; 32]),
                slhDsaSig: Bytes::from_static(&[0xcc, 0xdd]),
            }),
            r#"{"RegisterV4":{"account":"0x1111111111111111111111111111111111111111","schnorrVK":{"x":"0x1","y":"0x2"},"commission":250,"schnorrSig":"0xaabb","metadataUri":"https://example.com","x25519Key":"0x2222222222222222222222222222222222222222222222222222222222222222","p2pAddr":"localhost:8080","slhDsaVK":"0x3333333333333333333333333333333333333333333333333333333333333333","slhDsaSig":"0xccdd"}}"#,
        ),
        (
            StakeTableEvent::SlhDsaKeyUpdate(SlhDsaKeyUpdated {
                validator: account,
                slhDsaVK: FixedBytes([0x33; 32]),
                slhDsaSig: Bytes::from_static(&[0xcc, 0xdd]),
            }),
            r#"{"SlhDsaKeyUpdate":{"validator":"0x1111111111111111111111111111111111111111","slhDsaVK":"0x3333333333333333333333333333333333333333333333333333333333333333","slhDsaSig":"0xccdd"}}"#,
        ),
        (
            StakeTableEvent::KeyUpdateV4(ConsensusKeysUpdatedV4 {
                account,
                schnorrVK: schnorr_vk.into(),
                schnorrSig: Bytes::from_static(&[0xaa, 0xbb]),
                slhDsaVK: FixedBytes([0x33; 32]),
                slhDsaSig: Bytes::from_static(&[0xcc, 0xdd]),
            }),
            r#"{"KeyUpdateV4":{"account":"0x1111111111111111111111111111111111111111","schnorrVK":{"x":"0x1","y":"0x2"},"schnorrSig":"0xaabb","slhDsaVK":"0x3333333333333333333333333333333333333333333333333333333333333333","slhDsaSig":"0xccdd"}}"#,
        ),
    ];
    for (event, json) in events {
        assert_eq!(serde_json::to_string(&event).unwrap(), json);
        let decoded: StakeTableEvent = serde_json::from_str(json).unwrap();
        assert!(decoded == event, "{json} decodes to another event");
    }
}

enum Rejected {
    Skipped(ExpectedStakeTableError),
    Fatal(StakeTableError),
}

/// How the state rejects `event`, after checking that it is left as it was.
#[track_caller]
fn rejected(state: &StakeTableState, event: impl Into<StakeTableEvent>) -> Rejected {
    let mut after = state.clone();
    let result = after.apply_event(event.into());
    assert_eq!(encode(&after), encode(state), "the state changed");
    assert_eq!(after.commit(), state.commit(), "the state changed");
    assert!(after == *state, "the state changed");
    match result {
        Ok(Ok(())) => panic!("the event was applied"),
        Ok(Err(err)) => Rejected::Skipped(err),
        Err(err) => Rejected::Fatal(err),
    }
}

#[track_caller]
fn apply(state: &mut StakeTableState, event: impl Into<StakeTableEvent>) {
    state.apply_event(event.into()).unwrap().unwrap();
}

fn registration(validator: &TestValidator, slh_dsa_key: &SlhDsaPrivKey) -> ValidatorRegisteredV4 {
    ValidatorRegisteredV4 {
        account: validator.account,
        schnorrVK: validator.schnorr_vk.into(),
        commission: validator.commission,
        schnorrSig: validator.schnorr_sig.clone(),
        metadataUri: "dummy-meta".to_string(),
        x25519Key: FixedBytes(validator.x25519_key),
        p2pAddr: validator.p2p_addr.clone(),
        slhDsaVK: FixedBytes(key_bytes(slh_dsa_key).into()),
        slhDsaSig: proof(slh_dsa_key, validator.account),
    }
}

fn slh_dsa_update(validator: Address, slh_dsa_key: &SlhDsaPrivKey) -> SlhDsaKeyUpdated {
    SlhDsaKeyUpdated {
        validator,
        slhDsaVK: FixedBytes(key_bytes(slh_dsa_key).into()),
        slhDsaSig: proof(slh_dsa_key, validator),
    }
}

/// A rotation to the Schnorr key of `validator` and to `slh_dsa_key`.
fn key_update(validator: &TestValidator, slh_dsa_key: &SlhDsaPrivKey) -> ConsensusKeysUpdatedV4 {
    ConsensusKeysUpdatedV4 {
        account: validator.account,
        schnorrVK: validator.schnorr_vk.into(),
        schnorrSig: validator.schnorr_sig.clone(),
        slhDsaVK: FixedBytes(key_bytes(slh_dsa_key).into()),
        slhDsaSig: proof(slh_dsa_key, validator.account),
    }
}

/// `validator` with `schnorr` as its Schnorr key, and a valid proof of it.
fn with_schnorr_key(validator: TestValidator, schnorr: &StateKeyPair) -> TestValidator {
    let signature = sign_address_schnorr(schnorr, validator.account);
    TestValidator {
        schnorr_vk: schnorr.ver_key().into(),
        schnorr_sig: StateSignatureSol::from(signature).into(),
        ..validator
    }
}

fn schnorr_key(validator: &TestValidator) -> StateVerKey {
    StateVerKey::try_from(validator.schnorr_vk).unwrap()
}

fn key_bytes(key: &SlhDsaPrivKey) -> SlhDsaKeyBytes {
    let bytes: [u8; 32] = key.public_key().as_bytes().try_into().unwrap();
    bytes.into()
}

fn proof(key: &SlhDsaPrivKey, account: Address) -> Bytes {
    let signature = sign_address_slh_dsa(key, account).unwrap();
    signature.as_bytes().to_vec().into()
}

/// `state` with `keys` as its used SLH-DSA keys.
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

/// The accounts of the active set at `version`, or none if no validator is eligible.
fn active(state: &StakeTableState, version: versions::Version) -> Option<Vec<Address>> {
    match ValidatorSet::from_state(state, version) {
        Ok(set) => {
            let mut accounts: Vec<_> = set.active_validators().keys().copied().collect();
            accounts.sort();
            Some(accounts)
        },
        Err(StakeTableError::NoValidValidators) => None,
        Err(err) => panic!("selecting the active set: {err}"),
    }
}

fn encode(state: &StakeTableState) -> Vec<u8> {
    let mut bytes = vec![];
    state.encode(&mut bytes);
    bytes
}
