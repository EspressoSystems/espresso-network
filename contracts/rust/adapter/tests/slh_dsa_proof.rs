//! The SLH-DSA proof of possession that `StakeTableV4` events carry, and the `authenticate*`
//! methods of the three V4 events.
//!
//! The contract checks only the length of a proof; nodes verify it. The proof is an SLH-DSA
//! signature over `abi.encode(account)`, the message the BLS and Schnorr proofs sign.

use alloy::{
    primitives::{Address, Bytes, FixedBytes, U256},
    providers::ProviderBuilder,
    sol_types::SolValue,
};
use hotshot_contract_adapter::{
    sol_types::{
        EdOnBN254PointSol,
        StakeTableV4::{self, ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
        stake_table_v4::EdOnBN254::EdOnBN254Point,
    },
    stake_table::{
        SlhDsaKeyBytes, StakeTableSolError, StateSignatureSol, authenticate_slh_dsa_sig,
        sign_address_schnorr, sign_address_slh_dsa,
    },
};
use hotshot_types::{
    light_client::{StateKeyPair, StateVerKey},
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
};

const SIG_LEN: usize = ConsensusParameterSet::SIGNATURE_LEN;

#[test]
fn proof_verifies_for_its_key_and_address() {
    let secret = slh_dsa_secret(1);
    let account = Address::repeat_byte(0x11);

    let proof = sign_address_slh_dsa(&secret, account).unwrap();
    assert_eq!(proof.as_bytes().len(), SIG_LEN);
    authenticate_slh_dsa_sig(&key_bytes(&secret), account, proof.as_bytes()).unwrap();
}

#[test]
fn proof_is_rejected_for_another_address_another_key_or_malformed_bytes() {
    let secret = slh_dsa_secret(2);
    let account = Address::repeat_byte(0x22);
    let key = key_bytes(&secret);
    let proof = sign_address_slh_dsa(&secret, account).unwrap();
    let proof = proof.as_bytes();

    let cases = [
        (
            "another address",
            key,
            Address::repeat_byte(0x23),
            proof.to_vec(),
        ),
        (
            "another key",
            key_bytes(&slh_dsa_secret(3)),
            account,
            proof.to_vec(),
        ),
        ("one byte flipped", key, account, flipped(proof).to_vec()),
        ("truncated", key, account, proof[..SIG_LEN - 1].to_vec()),
        ("extended", key, account, [proof, &[0]].concat()),
        ("empty", key, account, vec![]),
        (
            "garbage of the right length",
            key,
            account,
            vec![0xa5; SIG_LEN],
        ),
    ];
    for (case, key, address, sig) in cases {
        let result = authenticate_slh_dsa_sig(&key, address, &sig);
        assert!(
            matches!(result, Err(StakeTableSolError::InvalidSlhDsaSignature)),
            "{case}: {result:?}"
        );
    }
}

#[test]
fn proof_signs_the_abi_encoded_address() {
    let secret = slh_dsa_secret(4);
    let account = Address::repeat_byte(0x44);
    let key = key_bytes(&secret);
    let encoded = account.abi_encode();
    assert_eq!(encoded, [&[0u8; 12][..], account.as_slice()].concat());

    let over_encoded = secret.sign(&encoded).unwrap();
    authenticate_slh_dsa_sig(&key, account, over_encoded.as_bytes()).unwrap();

    let over_raw_address = secret.sign(account.as_slice()).unwrap();
    let result = authenticate_slh_dsa_sig(&key, account, over_raw_address.as_bytes());
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidSlhDsaSignature)),
        "{result:?}"
    );

    let proof = sign_address_slh_dsa(&secret, account).unwrap();
    secret.public_key().verify(&encoded, &proof).unwrap();
}

#[test]
fn registration_event_authenticates_each_key_on_its_own() {
    let keys = Keys::new(5);
    let event = keys.registration();
    assert_eq!(
        event.authenticate_schnorr().unwrap(),
        keys.schnorr.ver_key()
    );
    assert_eq!(
        event.authenticate_slh_dsa().unwrap(),
        key_bytes(&keys.slh_dsa)
    );

    let bad_schnorr_sig = ValidatorRegisteredV4 {
        schnorrSig: schnorr_proof(
            &StateKeyPair::generate_from_seed_indexed([6; 32], 0),
            keys.account,
        ),
        ..event.clone()
    };
    assert_bad_schnorr_sig(bad_schnorr_sig.authenticate_schnorr());

    let invalid_point = ValidatorRegisteredV4 {
        schnorrVK: invalid_schnorr_point(),
        ..event.clone()
    };
    assert_invalid_schnorr_key(invalid_point.authenticate_schnorr());

    let bad_slh_dsa_sig = ValidatorRegisteredV4 {
        slhDsaSig: flipped(&event.slhDsaSig).into(),
        ..event.clone()
    };
    assert_bad_slh_dsa_sig(bad_slh_dsa_sig.authenticate_slh_dsa());

    let other_slh_dsa_key = ValidatorRegisteredV4 {
        slhDsaVK: key_word(&slh_dsa_secret(7)),
        ..event
    };
    assert_bad_slh_dsa_sig(other_slh_dsa_key.authenticate_slh_dsa());
}

#[test]
fn key_update_event_authenticates_each_key_on_its_own() {
    let keys = Keys::new(8);
    let event = keys.key_update();
    assert_eq!(
        event.authenticate_schnorr().unwrap(),
        keys.schnorr.ver_key()
    );
    assert_eq!(
        event.authenticate_slh_dsa().unwrap(),
        key_bytes(&keys.slh_dsa)
    );

    let bad_schnorr_sig = ConsensusKeysUpdatedV4 {
        schnorrSig: schnorr_proof(
            &StateKeyPair::generate_from_seed_indexed([9; 32], 0),
            keys.account,
        ),
        ..event.clone()
    };
    assert_bad_schnorr_sig(bad_schnorr_sig.authenticate_schnorr());

    let invalid_point = ConsensusKeysUpdatedV4 {
        schnorrVK: invalid_schnorr_point(),
        ..event.clone()
    };
    assert_invalid_schnorr_key(invalid_point.authenticate_schnorr());

    let bad_slh_dsa_sig = ConsensusKeysUpdatedV4 {
        slhDsaSig: flipped(&event.slhDsaSig).into(),
        ..event
    };
    assert_bad_slh_dsa_sig(bad_slh_dsa_sig.authenticate_slh_dsa());
}

#[test]
fn slh_dsa_key_update_event_authenticates_its_key() {
    let keys = Keys::new(10);
    let event = SlhDsaKeyUpdated {
        validator: keys.account,
        slhDsaVK: key_word(&keys.slh_dsa),
        slhDsaSig: slh_dsa_proof(&keys.slh_dsa, keys.account),
    };
    assert_eq!(event.authenticate().unwrap(), key_bytes(&keys.slh_dsa));

    let bad_sig = SlhDsaKeyUpdated {
        slhDsaSig: flipped(&event.slhDsaSig).into(),
        ..event.clone()
    };
    assert_bad_slh_dsa_sig(bad_sig.authenticate());

    let other_validator = SlhDsaKeyUpdated {
        validator: Address::repeat_byte(0x0b),
        ..event
    };
    assert_bad_slh_dsa_sig(other_validator.authenticate());
}

/// Guard (tracker F19): the signature length the contract accepts is the one the consensus
/// parameter set produces, and the contract's `bytes32` holds the set's public key. Passes before
/// and after the change; it fails only if one side changes its parameter set alone.
#[tokio::test]
async fn contract_slh_dsa_lengths_match_the_consensus_parameter_set() {
    let provider = ProviderBuilder::new().connect_anvil_with_wallet();
    let contract = StakeTableV4::deploy(&provider).await.unwrap();
    let contract_sig_len = contract.SLH_DSA_SIG_LENGTH().call().await.unwrap();
    assert_eq!(contract_sig_len, U256::from(SIG_LEN));

    let secret = slh_dsa_secret(12);
    let sig = secret.sign(b"any message").unwrap();
    assert_eq!(sig.as_bytes().len(), SIG_LEN);

    assert_eq!(ConsensusParameterSet::PUBLIC_KEY_LEN, 32);
    assert_eq!(secret.public_key().as_bytes().len(), 32);
}

/// The keys of one validator, derived from `seed`.
struct Keys {
    account: Address,
    schnorr: StateKeyPair,
    slh_dsa: SlhDsaPrivKey,
}

impl Keys {
    fn new(seed: u8) -> Self {
        Self {
            account: Address::repeat_byte(seed),
            schnorr: StateKeyPair::generate_from_seed_indexed([seed; 32], 0),
            slh_dsa: slh_dsa_secret(seed),
        }
    }

    /// A registration with valid proofs for both keys.
    fn registration(&self) -> ValidatorRegisteredV4 {
        ValidatorRegisteredV4 {
            account: self.account,
            schnorrVK: v4_point(self.schnorr.ver_key()),
            commission: 500,
            schnorrSig: schnorr_proof(&self.schnorr, self.account),
            metadataUri: "https://example.com/metadata".to_string(),
            x25519Key: FixedBytes([0x25; 32]),
            p2pAddr: "127.0.0.1:9000".to_string(),
            slhDsaVK: key_word(&self.slh_dsa),
            slhDsaSig: slh_dsa_proof(&self.slh_dsa, self.account),
        }
    }

    /// A key update with valid proofs for both keys.
    fn key_update(&self) -> ConsensusKeysUpdatedV4 {
        ConsensusKeysUpdatedV4 {
            account: self.account,
            schnorrVK: v4_point(self.schnorr.ver_key()),
            schnorrSig: schnorr_proof(&self.schnorr, self.account),
            slhDsaVK: key_word(&self.slh_dsa),
            slhDsaSig: slh_dsa_proof(&self.slh_dsa, self.account),
        }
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

/// Signs the proof's message directly, so that the `authenticate*` tests do not depend on
/// `sign_address_slh_dsa`.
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

fn flipped(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    bytes
}

fn assert_bad_schnorr_sig<T: std::fmt::Debug>(result: Result<T, StakeTableSolError>) {
    assert!(
        matches!(
            result,
            Err(StakeTableSolError::InvalidSchnorrSignature(_)
                | StakeTableSolError::SchnorrSigDeserializationError(_))
        ),
        "{result:?}"
    );
}

fn assert_invalid_schnorr_key<T: std::fmt::Debug>(result: Result<T, StakeTableSolError>) {
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidSchnorrKey)),
        "{result:?}"
    );
}

fn assert_bad_slh_dsa_sig<T: std::fmt::Debug>(result: Result<T, StakeTableSolError>) {
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidSlhDsaSignature)),
        "{result:?}"
    );
}
