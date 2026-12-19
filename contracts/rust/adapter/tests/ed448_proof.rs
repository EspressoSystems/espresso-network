//! The Ed448 proof of possession of `StakeTableV4`, and the three events that carry it beside the
//! SLH-DSA proof.
//!
//! An event sets both post-quantum keys or neither: `authenticate_hybrid` returns the pair only
//! when both proofs verify for the event's account. SLH-DSA is checked first, and
//! `ConsensusKeysUpdatedV4` checks its Schnorr proof before both. An Ed448 error that the bytes of
//! the event decide is an invalid proof; any other error says nothing about the proof.

use alloy::primitives::{Address, Bytes, FixedBytes};
use hotshot_contract_adapter::{
    sol_types::{
        EdOnBN254PointSol,
        StakeTableV4::{ConsensusKeysUpdatedV4, SlhDsaKeyUpdated, ValidatorRegisteredV4},
    },
    stake_table::{
        Ed448KeyBytes, HybridKeyBytes, SlhDsaKeyBytes, StakeTableSolError, StateSignatureSol,
        authenticate_ed448_sig, sign_address_ed448, sign_address_schnorr, sign_address_slh_dsa,
    },
};
use hotshot_types::{
    ed448::{self, Ed448PrivKey, Ed448PubKey, Ed448Signature},
    light_client::StateKeyPair,
    slh_dsa::SlhDsaPrivKey,
};

/// The proof that the staking tools make is the one a node accepts.
#[test]
fn ed448_proof_of_the_address_verifies() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let proof = sign_address_ed448(&key, address).unwrap();

    authenticate_ed448_sig(&key_bytes(&key), address, proof.as_bytes()).unwrap();
}

/// A proof binds the key to one account, so another account cannot replay it.
#[test]
fn ed448_proof_for_another_address_is_invalid() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let other = Address::random();
    assert_ne!(address, other);
    let proof = sign_address_ed448(&key, other).unwrap();

    assert_invalid_ed448_signature(
        "proof for another address",
        authenticate_ed448_sig(&key_bytes(&key), address, proof.as_bytes()),
    );
}

/// A proof shows possession of one key: it must not vouch for another key.
#[test]
fn ed448_proof_under_another_key_is_invalid() {
    let key = Ed448PrivKey::generate().unwrap();
    let other = Ed448PrivKey::generate().unwrap();
    assert_ne!(key.public_key(), other.public_key());
    let address = Address::random();
    let proof = sign_address_ed448(&key, address).unwrap();

    assert_invalid_ed448_signature(
        "proof under another key",
        authenticate_ed448_sig(&key_bytes(&other), address, proof.as_bytes()),
    );
}

/// The proof signs the address as `abi.encode` pads it to a word, as the SLH-DSA and BLS proofs
/// do; a node that took the 20 raw bytes would disagree with the tools.
#[test]
fn ed448_signature_over_the_raw_address_bytes_is_invalid() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let unpadded = key.sign(address.as_slice()).unwrap();

    assert_invalid_ed448_signature(
        "signature over the raw address",
        authenticate_ed448_sig(&key_bytes(&key), address, unpadded.as_bytes()),
    );
}

/// The contract rejects these lengths, so they reach a node only through a bug: still an invalid
/// proof, and not a panic.
#[test]
fn ed448_signature_of_a_wrong_length_is_invalid() {
    let key = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let proof = sign_address_ed448(&key, address).unwrap();
    let mut too_long = proof.as_bytes().to_vec();
    too_long.push(0);

    for wrong_length in [&[][..], &proof.as_bytes()[..113], &too_long[..]] {
        let len = wrong_length.len();
        let result = authenticate_ed448_sig(&key_bytes(&key), address, wrong_length);
        assert!(
            matches!(
                result,
                Err(StakeTableSolError::InvalidEd448Signature(
                    ed448::Error::SignatureLength {
                        expected: 114,
                        actual,
                    }
                )) if actual == len
            ),
            "length {len}: {result:?}"
        );
    }
}

/// Under a key of small order one signature verifies for every message: the identity key with
/// `R` = the identity and `S` = 0. Nobody holds the secret of such a key.
#[test]
fn small_order_ed448_key_is_invalid() {
    let mut identity = [0u8; Ed448PubKey::LEN];
    identity[0] = 1;
    let mut forgery = [0u8; Ed448Signature::LEN];
    forgery[0] = 1;

    for signature in [&forgery[..], &[0xa5; Ed448Signature::LEN][..]] {
        assert_invalid_ed448_signature(
            "small-order key",
            authenticate_ed448_sig(&Ed448KeyBytes::from(identity), Address::random(), signature),
        );
    }
}

/// The contract takes any canonical encoding, also one that is no point: no `x` goes with
/// `y` = 2. Such a key is an invalid proof, never a panic in the conversion to an Ed448 key, so
/// the `expect` in that conversion must stay unreachable.
#[test]
fn ed448_key_that_encodes_no_point_is_an_invalid_proof() {
    let mut no_point = [0u8; Ed448PubKey::LEN];
    no_point[0] = 2;
    let signer = Ed448PrivKey::generate().unwrap();
    let address = Address::random();
    let proof = sign_address_ed448(&signer, address).unwrap();

    assert_invalid_ed448_signature(
        "key that encodes no point",
        authenticate_ed448_sig(&Ed448KeyBytes::from(no_point), address, proof.as_bytes()),
    );

    let mut fields = Validator::generate().sign(address);
    fields.ed448_vk = Bytes::copy_from_slice(&no_point);
    for (event, result) in fields.authenticate_each() {
        assert_invalid_ed448(event, result);
    }
}

/// An event's `ed448VK` is `bytes`: the conversion keeps the 57 bytes as L1 gives them.
#[test]
fn ed448_key_bytes_from_a_57_byte_slice_keeps_the_bytes() {
    let bytes: Vec<u8> = (0..57).map(|i| 0xa0 ^ i).collect();
    let key = Ed448KeyBytes::try_from(bytes.as_slice()).unwrap();
    assert_eq!(key.as_slice(), bytes.as_slice());
}

/// A key of another length is what the event decides, so it is a length error, not a panic.
#[test]
fn ed448_key_bytes_from_a_slice_of_another_length_fails() {
    for len in [0, 56, 58] {
        let result = Ed448KeyBytes::try_from(vec![0xcd; len].as_slice());
        assert!(
            matches!(
                result,
                Err(ed448::Error::PublicKeyLength {
                    expected: 57,
                    actual,
                }) if actual == len
            ),
            "length {len}: {result:?}"
        );
    }
}

/// The type holds bytes without parsing the point; verification is what rejects such a key.
#[test]
fn ed448_key_bytes_from_57_bytes_that_are_no_point_convert() {
    let bytes = [0xff; 57];
    let key = Ed448KeyBytes::try_from(&bytes[..]).unwrap();
    assert_eq!(key.as_slice(), bytes.as_slice());
}

/// These errors come from the bytes of the event, so every node reaches the same verdict.
#[test]
fn ed448_errors_the_event_decides_are_invalid_signatures() {
    assert!(matches!(
        StakeTableSolError::from(ed448::Error::InvalidSignature),
        StakeTableSolError::InvalidEd448Signature(ed448::Error::InvalidSignature)
    ));
    assert!(matches!(
        StakeTableSolError::from(ed448::Error::PublicKeyLength {
            expected: 57,
            actual: 3,
        }),
        StakeTableSolError::InvalidEd448Signature(ed448::Error::PublicKeyLength {
            expected: 57,
            actual: 3,
        })
    ));
    assert!(matches!(
        StakeTableSolError::from(ed448::Error::SignatureLength {
            expected: 114,
            actual: 5,
        }),
        StakeTableSolError::InvalidEd448Signature(ed448::Error::SignatureLength {
            expected: 114,
            actual: 5,
        })
    ));
}

/// Any other error says nothing about the proof: read as an invalid proof, it would drop a key on
/// this node only.
#[test]
fn ed448_errors_the_event_does_not_decide_are_internal() {
    assert!(matches!(
        StakeTableSolError::from(ed448::Error::Unsupported),
        StakeTableSolError::Ed448Internal(ed448::Error::Unsupported)
    ));
    assert!(matches!(
        StakeTableSolError::from(ed448::Error::SecretKeyLength {
            expected: 57,
            actual: 7,
        }),
        StakeTableSolError::Ed448Internal(ed448::Error::SecretKeyLength {
            expected: 57,
            actual: 7,
        })
    ));
    let result = StakeTableSolError::from(ed448::Error::Tag {
        expected: Ed448PubKey::TAG,
        actual: "OTHER_TAG".to_string(),
    });
    assert!(
        matches!(
            &result,
            StakeTableSolError::Ed448Internal(ed448::Error::Tag { expected, actual })
                if *expected == Ed448PubKey::TAG && actual == "OTHER_TAG"
        ),
        "{result:?}"
    );
}

/// The keys a node stores are the ones the event carries, unchanged.
#[test]
fn valid_proofs_give_both_pq_keys() {
    let fields = Validator::generate().sign(Address::random());
    let expected = fields.hybrid_keys();

    for (event, result) in fields.authenticate_each() {
        assert_eq!(result.unwrap(), expected, "{event}");
    }
}

/// A valid SLH-DSA proof must not carry an Ed448 proof made for another account.
#[test]
fn ed448_proof_for_another_address_fails_each_event() {
    let validator = Validator::generate();
    let mut fields = validator.sign(Address::random());
    fields.ed448_sig = ed448_proof(&validator.ed448, Address::random());

    for (event, result) in fields.authenticate_each() {
        assert_invalid_ed448(event, result);
    }
}

/// Another validator's Ed448 key and its valid proof, copied into an event, must not pass: the
/// proof is bound to the other account.
#[test]
fn ed448_key_and_proof_of_another_validator_fail_each_event() {
    let theirs = Validator::generate().sign(Address::random());
    let mut fields = Validator::generate().sign(Address::random());
    fields.ed448_vk = theirs.ed448_vk;
    fields.ed448_sig = theirs.ed448_sig;

    for (event, result) in fields.authenticate_each() {
        assert_invalid_ed448(event, result);
    }
}

/// A valid Ed448 proof must not carry a bad SLH-DSA proof.
#[test]
fn bad_slh_dsa_proof_fails_each_event_with_a_valid_ed448_proof() {
    let validator = Validator::generate();
    let mut fields = validator.sign(Address::random());
    fields.slh_dsa_sig = slh_dsa_proof(&validator.slh_dsa, Address::random());

    for (event, result) in fields.authenticate_each() {
        assert_invalid_slh_dsa(event, result);
    }
}

/// SLH-DSA is checked first, so a node that cannot run Ed448 still decides an event whose SLH-DSA
/// proof fails.
#[test]
fn both_bad_pq_proofs_fail_on_slh_dsa_first() {
    let validator = Validator::generate();
    let mut fields = validator.sign(Address::random());
    fields.slh_dsa_sig = slh_dsa_proof(&validator.slh_dsa, Address::random());
    fields.ed448_sig = ed448_proof(&validator.ed448, Address::random());

    for (event, result) in fields.authenticate_each() {
        assert_invalid_slh_dsa(event, result);
    }
}

/// `ed448VK` is `bytes` in the event: a key of another length is an invalid proof, not a panic.
#[test]
fn ed448_key_of_a_wrong_length_fails_each_event() {
    let fields = Validator::generate().sign(Address::random());

    for len in [0, 56, 58] {
        let mut wrong = fields.clone();
        wrong.ed448_vk = Bytes::from(vec![0xcd; len]);
        for (event, result) in wrong.authenticate_each() {
            assert!(
                matches!(
                    result,
                    Err(StakeTableSolError::InvalidEd448Signature(
                        ed448::Error::PublicKeyLength { .. }
                    ))
                ),
                "{event}, key length {len}: {result:?}"
            );
        }
    }
}

/// `ed448Sig` is `bytes` in the event: a signature of another length is an invalid proof, not a
/// panic.
#[test]
fn ed448_signature_of_a_wrong_length_fails_each_event() {
    let fields = Validator::generate().sign(Address::random());

    for len in [0, 113, 115] {
        let mut wrong = fields.clone();
        wrong.ed448_sig = Bytes::from(vec![0xcd; len]);
        for (event, result) in wrong.authenticate_each() {
            assert!(
                matches!(
                    result,
                    Err(StakeTableSolError::InvalidEd448Signature(
                        ed448::Error::SignatureLength { .. }
                    ))
                ),
                "{event}, signature length {len}: {result:?}"
            );
        }
    }
}

/// A key update rotates all three keys, so it returns the Schnorr key beside the pair.
#[test]
fn keys_update_returns_the_schnorr_key_beside_the_pq_keys() {
    let validator = Validator::generate();
    let fields = validator.sign(Address::random());

    let (schnorr, pq) = fields.keys_update().authenticate_hybrid().unwrap();
    assert_eq!(schnorr, validator.schnorr.ver_key());
    assert_eq!(pq, fields.hybrid_keys());
}

/// All or nothing: valid post-quantum proofs must not carry a bad Schnorr proof.
#[test]
fn keys_update_with_a_bad_schnorr_proof_fails_with_valid_pq_proofs() {
    let mut fields = Validator::generate().sign(Address::random());
    fields.schnorr_sig = schnorr_proof(&StateKeyPair::generate(), fields.account);

    let result = fields.keys_update().authenticate_hybrid();
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidSchnorrSignature(_))),
        "{result:?}"
    );
}

/// The Schnorr proof is checked first, as `authenticate` does.
#[test]
fn keys_update_checks_the_schnorr_proof_before_ed448() {
    let validator = Validator::generate();
    let mut fields = validator.sign(Address::random());
    fields.schnorr_sig = schnorr_proof(&StateKeyPair::generate(), fields.account);
    fields.ed448_sig = ed448_proof(&validator.ed448, Address::random());

    let result = fields.keys_update().authenticate_hybrid();
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidSchnorrSignature(_))),
        "{result:?}"
    );
}

/// A registration with a failed Schnorr proof still registers the validator, unauthenticated, so
/// its post-quantum keys must not depend on that proof.
#[test]
fn registration_pq_keys_do_not_depend_on_the_schnorr_proof() {
    let mut fields = Validator::generate().sign(Address::random());
    fields.schnorr_sig = schnorr_proof(&StateKeyPair::generate(), fields.account);
    assert_eq!(
        fields.registration().authenticate_hybrid().unwrap(),
        fields.hybrid_keys()
    );
}

/// The keys of one validator.
struct Validator {
    schnorr: StateKeyPair,
    slh_dsa: SlhDsaPrivKey,
    ed448: Ed448PrivKey,
}

impl Validator {
    fn generate() -> Self {
        Self {
            schnorr: StateKeyPair::generate(),
            slh_dsa: SlhDsaPrivKey::generate().unwrap(),
            ed448: Ed448PrivKey::generate().unwrap(),
        }
    }

    /// The fields of an event in which this validator sets its keys for `account`, with valid
    /// proofs.
    fn sign(&self, account: Address) -> EventFields {
        EventFields {
            account,
            schnorr_vk: EdOnBN254PointSol::from(self.schnorr.ver_key()),
            schnorr_sig: schnorr_proof(&self.schnorr, account),
            slh_dsa_vk: FixedBytes::from_slice(self.slh_dsa.public_key().as_bytes()),
            slh_dsa_sig: slh_dsa_proof(&self.slh_dsa, account),
            ed448_vk: Bytes::copy_from_slice(self.ed448.public_key().as_bytes()),
            ed448_sig: ed448_proof(&self.ed448, account),
        }
    }
}

/// The fields that the three events share, so that a test changes one of them in all three.
#[derive(Clone)]
struct EventFields {
    account: Address,
    schnorr_vk: EdOnBN254PointSol,
    schnorr_sig: Bytes,
    slh_dsa_vk: FixedBytes<32>,
    slh_dsa_sig: Bytes,
    ed448_vk: Bytes,
    ed448_sig: Bytes,
}

impl EventFields {
    fn registration(&self) -> ValidatorRegisteredV4 {
        ValidatorRegisteredV4 {
            account: self.account,
            schnorrVK: self.schnorr_vk.into(),
            commission: 500,
            schnorrSig: self.schnorr_sig.clone(),
            metadataUri: "https://example.com/metadata".to_string(),
            x25519Key: FixedBytes([0x25; 32]),
            p2pAddr: "127.0.0.1:9000".to_string(),
            slhDsaVK: self.slh_dsa_vk,
            slhDsaSig: self.slh_dsa_sig.clone(),
            ed448VK: self.ed448_vk.clone(),
            ed448Sig: self.ed448_sig.clone(),
        }
    }

    fn slh_dsa_key_update(&self) -> SlhDsaKeyUpdated {
        SlhDsaKeyUpdated {
            validator: self.account,
            slhDsaVK: self.slh_dsa_vk,
            slhDsaSig: self.slh_dsa_sig.clone(),
            ed448VK: self.ed448_vk.clone(),
            ed448Sig: self.ed448_sig.clone(),
        }
    }

    fn keys_update(&self) -> ConsensusKeysUpdatedV4 {
        ConsensusKeysUpdatedV4 {
            account: self.account,
            schnorrVK: self.schnorr_vk.into(),
            schnorrSig: self.schnorr_sig.clone(),
            slhDsaVK: self.slh_dsa_vk,
            slhDsaSig: self.slh_dsa_sig.clone(),
            ed448VK: self.ed448_vk.clone(),
            ed448Sig: self.ed448_sig.clone(),
        }
    }

    /// `authenticate_hybrid` of each event, by name. The Schnorr key that
    /// `ConsensusKeysUpdatedV4` also returns is left out; its own tests check it.
    fn authenticate_each(&self) -> [(&'static str, Result<HybridKeyBytes, StakeTableSolError>); 3] {
        [
            (
                "ValidatorRegisteredV4",
                self.registration().authenticate_hybrid(),
            ),
            (
                "SlhDsaKeyUpdated",
                self.slh_dsa_key_update().authenticate_hybrid(),
            ),
            (
                "ConsensusKeysUpdatedV4",
                self.keys_update()
                    .authenticate_hybrid()
                    .map(|(_schnorr, pq)| pq),
            ),
        ]
    }

    /// The two post-quantum keys as the event's fields carry them.
    fn hybrid_keys(&self) -> HybridKeyBytes {
        let ed448: [u8; 57] = self.ed448_vk.as_ref().try_into().unwrap();
        HybridKeyBytes {
            slh_dsa: SlhDsaKeyBytes::from(self.slh_dsa_vk.0),
            ed448: Ed448KeyBytes::from(ed448),
        }
    }
}

fn key_bytes(key: &Ed448PrivKey) -> Ed448KeyBytes {
    let bytes: [u8; 57] = key.public_key().as_bytes().try_into().unwrap();
    Ed448KeyBytes::from(bytes)
}

fn schnorr_proof(key: &StateKeyPair, account: Address) -> Bytes {
    StateSignatureSol::from(sign_address_schnorr(key, account)).into()
}

fn slh_dsa_proof(key: &SlhDsaPrivKey, account: Address) -> Bytes {
    Bytes::copy_from_slice(sign_address_slh_dsa(key, account).unwrap().as_bytes())
}

fn ed448_proof(key: &Ed448PrivKey, account: Address) -> Bytes {
    Bytes::copy_from_slice(sign_address_ed448(key, account).unwrap().as_bytes())
}

#[track_caller]
fn assert_invalid_ed448_signature(what: &str, result: Result<(), StakeTableSolError>) {
    assert!(
        matches!(
            result,
            Err(StakeTableSolError::InvalidEd448Signature(
                ed448::Error::InvalidSignature
            ))
        ),
        "{what}: {result:?}"
    );
}

#[track_caller]
fn assert_invalid_ed448<T: std::fmt::Debug>(event: &str, result: Result<T, StakeTableSolError>) {
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidEd448Signature(_))),
        "{event}: {result:?}"
    );
}

#[track_caller]
fn assert_invalid_slh_dsa<T: std::fmt::Debug>(event: &str, result: Result<T, StakeTableSolError>) {
    assert!(
        matches!(result, Err(StakeTableSolError::InvalidSlhDsaSignature(_))),
        "{event}: {result:?}"
    );
}
