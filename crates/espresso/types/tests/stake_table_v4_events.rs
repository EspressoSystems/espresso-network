//! `StakeTableState::apply_event` for the three events `StakeTableV4` adds: a registration with
//! an SLH-DSA key and no BLS key, an SLH-DSA key update, and an update of the Schnorr and
//! SLH-DSA keys together. Also the commitment and RLP of the used SLH-DSA keys.
//!
//! The contract checks only the length of an SLH-DSA proof of possession, so the node verifies
//! it, as it verifies the Schnorr proof. A proof here is an SLH-DSA signature over
//! `abi.encode(account)`, signed directly so that these tests do not depend on the adapter's
//! signing helper.

use alloy::{
    primitives::{Address, Bytes, FixedBytes, U256},
    sol_types::SolValue,
};
use committable::Committable;
use espresso_types::{
    StakeTableState,
    testing::TestValidator,
    v0_3::{ExpectedStakeTableError, StakeTableError, StakeTableEvent},
};
use hotshot_contract_adapter::{
    sol_types::{
        EdOnBN254PointSol,
        StakeTableV3::{Delegated, ValidatorExit, ValidatorRegisteredV3},
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
        stake_table_v4::EdOnBN254::EdOnBN254Point,
    },
    stake_table::{SlhDsaKeyBytes, StateSignatureSol, sign_address_schnorr},
};
use hotshot_types::{
    addr::NetAddr,
    light_client::{StateKeyPair, StateVerKey},
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
    x25519,
};
use rstest::rstest;

const COMMISSION: u16 = 750;
const P2P_ADDR: &str = "127.0.0.1:9000";

type ApplyResult = Result<Result<(), ExpectedStakeTableError>, StakeTableError>;

// --- RegisterV4 ---

#[test]
fn register_v4_with_valid_proofs_adds_an_authenticated_validator_without_bls_key() {
    let keys = V4Keys::new(1);
    let mut state = StakeTableState::default();
    apply(&mut state, keys.registration());

    let v = &state.validators()[&keys.account];
    assert_eq!(v.stake_table_key, None);
    assert_eq!(v.state_ver_key, Some(keys.schnorr_key()));
    assert_eq!(v.slh_dsa_key, Some(keys.slh_dsa_key()));
    assert!(v.authenticated);
    assert_eq!(v.x25519_key, Some(keys.x25519));
    assert_eq!(v.p2p_addr, Some(P2P_ADDR.parse::<NetAddr>().unwrap()));
    assert_eq!(v.commission, COMMISSION);
    assert_eq!(v.stake, U256::ZERO);
    assert!(v.delegators.is_empty());

    assert!(state.used_slh_dsa_keys().contains(&keys.slh_dsa_key()));
    assert!(state.used_schnorr_keys().contains(&keys.schnorr_key()));
    assert!(state.used_x25519_keys().contains(&keys.x25519));
    assert!(state.used_bls_keys().is_empty());
}

#[test]
fn register_v4_with_a_bad_slh_dsa_proof_registers_without_the_key() {
    let keys = V4Keys::new(2);
    let mut event = keys.registration();
    event.slhDsaSig = flipped(&event.slhDsaSig);
    let mut state = StakeTableState::default();
    apply(&mut state, event);

    let v = &state.validators()[&keys.account];
    assert_eq!(v.slh_dsa_key, None);
    assert!(!v.authenticated);
    assert_eq!(v.state_ver_key, Some(keys.schnorr_key()));
    assert!(!state.used_slh_dsa_keys().contains(&keys.slh_dsa_key()));
}

#[test]
fn register_v4_with_a_used_slh_dsa_key_registers_without_the_key() {
    let first = V4Keys::new(3);
    let second = V4Keys {
        slh_dsa: first.slh_dsa.clone(),
        ..V4Keys::new(4)
    };
    let mut state = registered(&[&first]);
    apply(&mut state, second.registration());

    let v = &state.validators()[&second.account];
    assert_eq!(v.slh_dsa_key, None);
    assert!(!v.authenticated);
    let v = &state.validators()[&first.account];
    assert_eq!(v.slh_dsa_key, Some(first.slh_dsa_key()));
    assert!(v.authenticated);
}

#[test]
fn register_v4_with_a_bad_schnorr_proof_keeps_both_keys_unauthenticated() {
    let keys = V4Keys::new(5);
    let mut event = keys.registration();
    event.schnorrSig = schnorr_proof(&V4Keys::new(6).schnorr, keys.account);
    let mut state = StakeTableState::default();
    apply(&mut state, event);

    let v = &state.validators()[&keys.account];
    assert!(!v.authenticated);
    assert_eq!(v.slh_dsa_key, Some(keys.slh_dsa_key()));
    assert_eq!(v.state_ver_key, Some(keys.schnorr_key()));
    assert!(state.used_slh_dsa_keys().contains(&keys.slh_dsa_key()));
}

#[test]
fn register_v4_with_a_used_schnorr_key_registers_without_it() {
    let first = V4Keys::new(7);
    let keys = V4Keys {
        schnorr: first.schnorr.clone(),
        ..V4Keys::new(8)
    };
    let mut state = registered(&[&first]);
    apply(&mut state, keys.registration());

    let v = &state.validators()[&keys.account];
    assert_eq!(v.state_ver_key, None);
    assert!(!v.authenticated);
}

#[test]
fn register_v4_rejects_a_registered_account() {
    let first = V4Keys::new(9);
    let again = V4Keys {
        account: first.account,
        ..V4Keys::new(10)
    };
    let mut state = registered(&[&first]);

    let result = apply_unchanged(&mut state, again.registration());
    assert!(
        matches!(result, Err(StakeTableError::AlreadyRegistered(a)) if a == first.account),
        "{result:?}"
    );
}

#[test]
fn register_v4_rejects_an_exited_account() {
    let first = V4Keys::new(11);
    let again = V4Keys {
        account: first.account,
        ..V4Keys::new(12)
    };
    let mut state = registered(&[&first]);
    apply(
        &mut state,
        ValidatorExit {
            validator: first.account,
        },
    );

    let result = apply_unchanged(&mut state, again.registration());
    assert!(
        matches!(result, Err(StakeTableError::ValidatorAlreadyExited(a)) if a == first.account),
        "{result:?}"
    );
}

#[test]
fn register_v4_rejects_a_used_x25519_key() {
    let v3 = TestValidator::random();
    let keys = V4Keys {
        x25519: x25519::PublicKey::try_from(v3.x25519_key.as_slice()).unwrap(),
        ..V4Keys::new(13)
    };
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&v3));

    let result = apply_unchanged(&mut state, keys.registration());
    assert!(
        matches!(result, Err(StakeTableError::X25519KeyAlreadyUsed(_))),
        "{result:?}"
    );
}

#[test]
fn delegation_to_a_v4_validator_adds_stake() {
    let keys = V4Keys::new(14);
    let delegator = Address::repeat_byte(0xde);
    let mut state = registered(&[&keys]);
    apply(
        &mut state,
        Delegated {
            delegator,
            validator: keys.account,
            amount: U256::from(1000),
        },
    );

    let v = &state.validators()[&keys.account];
    assert_eq!(v.stake, U256::from(1000));
    assert_eq!(v.delegators.get(&delegator), Some(&U256::from(1000)));
}

// --- SlhDsaKeyUpdate ---

#[test]
fn slh_dsa_key_update_sets_the_key_of_an_authenticated_v3_validator() {
    let v3 = TestValidator::random();
    let secret = slh_dsa_secret(20);
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&v3));
    let before = state.validators()[&v3.account].clone();
    assert!(before.authenticated);

    apply(&mut state, slh_dsa_update(&secret, v3.account));

    let v = &state.validators()[&v3.account];
    assert_eq!(v.slh_dsa_key, Some(key_bytes(&secret)));
    assert!(v.authenticated);
    assert_eq!(v.stake_table_key, before.stake_table_key);
    assert_eq!(v.state_ver_key, before.state_ver_key);
    assert!(state.used_slh_dsa_keys().contains(&key_bytes(&secret)));
}

#[test]
fn slh_dsa_key_update_replaces_the_key_and_the_old_key_stays_used() {
    let v3 = TestValidator::random();
    let (old, new) = (slh_dsa_secret(21), slh_dsa_secret(22));
    let to_old = slh_dsa_update(&old, v3.account);
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&v3));
    apply(&mut state, to_old.clone());
    apply(&mut state, slh_dsa_update(&new, v3.account));

    assert_eq!(
        state.validators()[&v3.account].slh_dsa_key,
        Some(key_bytes(&new))
    );
    assert!(state.used_slh_dsa_keys().contains(&key_bytes(&old)));
    assert!(state.used_slh_dsa_keys().contains(&key_bytes(&new)));

    let result = apply_unchanged(&mut state, to_old);
    assert!(
        matches!(
            result,
            Ok(Err(ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_)))
        ),
        "{result:?}"
    );

    let later = V4Keys {
        slh_dsa: old,
        ..V4Keys::new(23)
    };
    apply(&mut state, later.registration());
    let v = &state.validators()[&later.account];
    assert_eq!(v.slh_dsa_key, None);
    assert!(!v.authenticated);
}

#[test]
fn slh_dsa_key_update_with_a_bad_proof_or_a_used_key_changes_nothing() {
    let v3 = TestValidator::random();
    let other = V4Keys::new(24);
    let mut state = registered(&[&other]);
    apply(&mut state, ValidatorRegisteredV3::from(&v3));

    let mut bad_proof = slh_dsa_update(&slh_dsa_secret(25), v3.account);
    bad_proof.slhDsaSig = flipped(&bad_proof.slhDsaSig);
    let result = apply_unchanged(&mut state, bad_proof);
    assert!(
        matches!(result, Ok(Err(ExpectedStakeTableError::InvalidSlhDsaProof))),
        "{result:?}"
    );

    let used_key = slh_dsa_update(&other.slh_dsa, v3.account);
    let result = apply_unchanged(&mut state, used_key);
    assert!(
        matches!(
            result,
            Ok(Err(ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_)))
        ),
        "{result:?}"
    );
}

#[test]
fn slh_dsa_key_update_of_an_unknown_validator_is_an_error() {
    let v3 = TestValidator::random();
    let unknown = Address::repeat_byte(0xee);
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&v3));

    let result = apply_unchanged(&mut state, slh_dsa_update(&slh_dsa_secret(26), unknown));
    assert!(
        matches!(result, Err(StakeTableError::ValidatorNotFound(a)) if a == unknown),
        "{result:?}"
    );
}

#[test]
fn slh_dsa_key_update_does_not_authenticate_an_unauthenticated_validator() {
    let keys = V4Keys::new(27);
    let mut registration = keys.registration();
    registration.slhDsaSig = flipped(&registration.slhDsaSig);
    let mut state = StakeTableState::default();
    apply(&mut state, registration);
    assert!(!state.validators()[&keys.account].authenticated);

    apply(&mut state, slh_dsa_update(&keys.slh_dsa, keys.account));

    let v = &state.validators()[&keys.account];
    assert_eq!(v.slh_dsa_key, Some(keys.slh_dsa_key()));
    assert!(!v.authenticated);
    assert!(state.used_slh_dsa_keys().contains(&keys.slh_dsa_key()));
}

// --- KeyUpdateV4 ---

#[test]
fn key_update_v4_authenticates_a_v4_validator_whose_slh_dsa_proof_failed() {
    let keys = V4Keys::new(30);
    let mut registration = keys.registration();
    registration.slhDsaSig = flipped(&registration.slhDsaSig);
    let mut state = StakeTableState::default();
    apply(&mut state, registration);
    assert!(!state.validators()[&keys.account].authenticated);

    let new = V4Keys {
        account: keys.account,
        ..V4Keys::new(31)
    };
    apply(&mut state, new.key_update());

    let v = &state.validators()[&keys.account];
    assert_eq!(v.state_ver_key, Some(new.schnorr_key()));
    assert_eq!(v.slh_dsa_key, Some(new.slh_dsa_key()));
    assert!(v.authenticated);
    assert!(state.used_schnorr_keys().contains(&new.schnorr_key()));
    assert!(state.used_slh_dsa_keys().contains(&new.slh_dsa_key()));
}

#[rstest]
#[case::authenticated(true)]
#[case::bls_proof_failed(false)]
fn key_update_v4_of_a_v3_validator_keeps_its_bls_key_and_authentication(
    #[case] bls_proof_valid: bool,
) {
    let mut v3 = TestValidator::random();
    if !bls_proof_valid {
        v3.bls_sig = TestValidator::random().bls_sig;
    }
    let mut state = StakeTableState::default();
    apply(&mut state, ValidatorRegisteredV3::from(&v3));
    let before = state.validators()[&v3.account].clone();
    assert_eq!(before.authenticated, bls_proof_valid);
    assert!(before.stake_table_key.is_some());

    let new = V4Keys {
        account: v3.account,
        ..V4Keys::new(32)
    };
    apply(&mut state, new.key_update());

    let v = &state.validators()[&v3.account];
    assert_eq!(v.state_ver_key, Some(new.schnorr_key()));
    assert_eq!(v.slh_dsa_key, Some(new.slh_dsa_key()));
    assert_eq!(v.stake_table_key, before.stake_table_key);
    assert_eq!(v.authenticated, bls_proof_valid);
    assert!(state.used_schnorr_keys().contains(&new.schnorr_key()));
    assert!(state.used_slh_dsa_keys().contains(&new.slh_dsa_key()));
}

/// One fault in an otherwise valid `ConsensusKeysUpdatedV4`.
#[derive(Clone, Copy, Debug)]
enum Fault {
    SchnorrProof,
    SchnorrPoint,
    SlhDsaProof,
    SchnorrKeyUsed,
    SlhDsaKeyUsed,
}

#[rstest]
#[case::bad_schnorr_proof(Fault::SchnorrProof)]
#[case::invalid_schnorr_point(Fault::SchnorrPoint)]
#[case::bad_slh_dsa_proof(Fault::SlhDsaProof)]
#[case::used_schnorr_key(Fault::SchnorrKeyUsed)]
#[case::used_slh_dsa_key(Fault::SlhDsaKeyUsed)]
fn key_update_v4_with_a_fault_changes_nothing(#[case] fault: Fault) {
    let target = V4Keys::new(33);
    let other = V4Keys::new(34);
    let mut state = registered(&[&target, &other]);
    let mut event = V4Keys {
        account: target.account,
        ..V4Keys::new(35)
    }
    .key_update();
    match fault {
        Fault::SchnorrProof => event.schnorrSig = schnorr_proof(&other.schnorr, target.account),
        Fault::SchnorrPoint => event.schnorrVK = invalid_schnorr_point(),
        Fault::SlhDsaProof => event.slhDsaSig = flipped(&event.slhDsaSig),
        Fault::SchnorrKeyUsed => {
            event.schnorrVK = v4_point(other.schnorr_key());
            event.schnorrSig = schnorr_proof(&other.schnorr, target.account);
        },
        Fault::SlhDsaKeyUsed => {
            event.slhDsaVK = key_word(&other.slh_dsa);
            event.slhDsaSig = slh_dsa_proof(&other.slh_dsa, target.account);
        },
    }

    let result = apply_unchanged(&mut state, event);
    let Ok(Err(err)) = &result else {
        panic!("{fault:?}: expected Ok(Err(_)), got {result:?}");
    };
    let expected = match fault {
        Fault::SchnorrProof => matches!(err, ExpectedStakeTableError::InvalidSchnorrProof),
        Fault::SchnorrPoint => matches!(err, ExpectedStakeTableError::InvalidSchnorrKey),
        Fault::SlhDsaProof => matches!(err, ExpectedStakeTableError::InvalidSlhDsaProof),
        Fault::SchnorrKeyUsed => matches!(err, ExpectedStakeTableError::SchnorrKeyAlreadyUsed(_)),
        Fault::SlhDsaKeyUsed => matches!(err, ExpectedStakeTableError::SlhDsaKeyAlreadyUsed(_)),
    };
    assert!(expected, "{fault:?}: {err:?}");
}

#[test]
fn key_update_v4_of_an_unknown_validator_is_an_error() {
    let mut state = registered(&[&V4Keys::new(36)]);
    let unknown = V4Keys::new(37);

    let result = apply_unchanged(&mut state, unknown.key_update());
    assert!(
        matches!(result, Err(StakeTableError::ValidatorNotFound(a)) if a == unknown.account),
        "{result:?}"
    );
}

// --- Commitment and RLP ---

#[test]
fn commit_covers_the_used_slh_dsa_keys_in_any_order() {
    let keys: Vec<SlhDsaKeyBytes> = (0..20u8).map(|i| SlhDsaKeyBytes::from([i; 32])).collect();
    let with_keys = |keys: &mut dyn Iterator<Item = &SlhDsaKeyBytes>| {
        StakeTableState::default()
            .with_used_slh_dsa_keys(keys.copied().collect())
            .commit()
    };

    let empty = StakeTableState::default().commit();
    let all = with_keys(&mut keys.iter());
    assert_ne!(all, empty);
    assert_eq!(all, with_keys(&mut keys.iter().rev()));
    assert_ne!(all, with_keys(&mut keys[1..].iter()));
    assert_ne!(
        with_keys(&mut keys[..1].iter()),
        with_keys(&mut keys[1..2].iter())
    );
}

/// `stake_table_state.snap.bin`, which `test_stake_table_state_serialization` pins, has no used
/// SLH-DSA keys: it must keep its bytes, and a state with keys must keep them through RLP.
#[test]
fn rlp_round_trips_used_slh_dsa_keys_and_keeps_the_reference_bytes_without_them() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../data/insta_snapshots")
        .join("espresso_types__reference_tests__stake_table_state.snap.bin");
    let reference = std::fs::read(&path).unwrap_or_else(|err| panic!("reading {path:?}: {err}"));
    let state: StakeTableState = alloy_rlp::decode_exact(&reference).unwrap();
    assert!(state.used_slh_dsa_keys().is_empty());
    assert_eq!(alloy_rlp::encode(&state), reference);

    let keys = (0..3u8).map(|i| SlhDsaKeyBytes::from([i; 32])).collect();
    let with_keys = state.with_used_slh_dsa_keys(keys);
    let bytes = alloy_rlp::encode(&with_keys);
    assert!(
        bytes != reference,
        "a state with used SLH-DSA keys encodes as one without them"
    );
    let decoded: StakeTableState = alloy_rlp::decode_exact(&bytes).unwrap();
    assert_eq!(decoded, with_keys);
}

// --- Helpers ---

/// The keys of one validator, derived from `seed`, for `StakeTableV4` events with valid proofs.
struct V4Keys {
    account: Address,
    schnorr: StateKeyPair,
    slh_dsa: SlhDsaPrivKey,
    x25519: x25519::PublicKey,
}

impl V4Keys {
    fn new(seed: u8) -> Self {
        Self {
            account: Address::repeat_byte(seed),
            schnorr: StateKeyPair::generate_from_seed_indexed([seed; 32], 0),
            slh_dsa: slh_dsa_secret(seed),
            x25519: x25519::Keypair::generated_from_seed_indexed([seed; 32], 0)
                .unwrap()
                .public_key(),
        }
    }

    fn schnorr_key(&self) -> StateVerKey {
        self.schnorr.ver_key()
    }

    fn slh_dsa_key(&self) -> SlhDsaKeyBytes {
        key_bytes(&self.slh_dsa)
    }

    fn registration(&self) -> ValidatorRegisteredV4 {
        ValidatorRegisteredV4 {
            account: self.account,
            schnorrVK: v4_point(self.schnorr_key()),
            commission: COMMISSION,
            schnorrSig: schnorr_proof(&self.schnorr, self.account),
            metadataUri: "https://example.com/metadata".to_string(),
            x25519Key: FixedBytes(self.x25519.as_bytes()),
            p2pAddr: P2P_ADDR.to_string(),
            slhDsaVK: key_word(&self.slh_dsa),
            slhDsaSig: slh_dsa_proof(&self.slh_dsa, self.account),
        }
    }

    fn key_update(&self) -> ConsensusKeysUpdatedV4 {
        ConsensusKeysUpdatedV4 {
            account: self.account,
            schnorrVK: v4_point(self.schnorr_key()),
            schnorrSig: schnorr_proof(&self.schnorr, self.account),
            slhDsaVK: key_word(&self.slh_dsa),
            slhDsaSig: slh_dsa_proof(&self.slh_dsa, self.account),
        }
    }
}

/// A state with `validators` registered, in order, with valid proofs.
fn registered(validators: &[&V4Keys]) -> StakeTableState {
    let mut state = StakeTableState::default();
    for keys in validators {
        apply(&mut state, keys.registration());
    }
    state
}

fn apply(state: &mut StakeTableState, event: impl Into<StakeTableEvent>) {
    state.apply_event(event.into()).unwrap().unwrap();
}

/// Applies `event`, which must fail, and checks that the state did not change.
fn apply_unchanged(state: &mut StakeTableState, event: impl Into<StakeTableEvent>) -> ApplyResult {
    let before = state.clone();
    let result = state.apply_event(event.into());
    assert!(
        !matches!(result, Ok(Ok(()))),
        "the event must not apply: {result:?}"
    );
    assert_eq!(*state, before, "a failed event changed the state");
    result
}

/// An SLH-DSA update of `validator`'s key to the key of `secret`, with a valid proof.
fn slh_dsa_update(secret: &SlhDsaPrivKey, validator: Address) -> SlhDsaKeyUpdated {
    SlhDsaKeyUpdated {
        validator,
        slhDsaVK: key_word(secret),
        slhDsaSig: slh_dsa_proof(secret, validator),
    }
}

fn slh_dsa_secret(seed: u8) -> SlhDsaPrivKey {
    SlhDsaPrivKey::from_seed(&[seed; ConsensusParameterSet::SEED_LEN]).unwrap()
}

fn key_bytes(secret: &SlhDsaPrivKey) -> SlhDsaKeyBytes {
    let bytes: [u8; 32] = secret.public_key().as_bytes().try_into().unwrap();
    SlhDsaKeyBytes::from(bytes)
}

/// The key as the contract's `bytes32`.
fn key_word(secret: &SlhDsaPrivKey) -> FixedBytes<32> {
    FixedBytes(key_bytes(secret).into())
}

/// The proof of possession: an SLH-DSA signature over `abi.encode(account)`.
fn slh_dsa_proof(secret: &SlhDsaPrivKey, account: Address) -> Bytes {
    secret
        .sign(&account.abi_encode())
        .unwrap()
        .as_bytes()
        .to_vec()
        .into()
}

fn schnorr_proof(key: &StateKeyPair, account: Address) -> Bytes {
    StateSignatureSol::from(sign_address_schnorr(key, account)).into()
}

fn v4_point(key: StateVerKey) -> EdOnBN254Point {
    EdOnBN254PointSol::from(key).into()
}

/// Not on the curve.
fn invalid_schnorr_point() -> EdOnBN254Point {
    EdOnBN254Point {
        x: U256::ZERO,
        y: U256::ZERO,
    }
}

fn flipped(bytes: &Bytes) -> Bytes {
    let mut bytes = bytes.to_vec();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    bytes.into()
}
