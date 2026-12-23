//! The two Ed448 verifiers against each other: OpenSSL, which nodes verify with, and the pure
//! verifier of builds without OpenSSL, which zkVM light clients verify with. A verdict that
//! differed between them would split the two, so both must give the same verdict on every input.
//!
//! The tests call both backends directly, without the small-order key check of
//! [`Ed448PubKey::verify`] in front of them. Keys come from seeded secrets, so a failure can be
//! reproduced.

mod vectors;

use alloy_primitives::hex;
use rand::{Rng, RngCore, SeedableRng};
use rand_chacha::ChaCha20Rng;

use self::vectors::CRAFTED;
use super::{
    Backend, Ed448PrivKey, Ed448PubKey, Ed448Signature, Error, SMALL_ORDER_KEYS, ossl, pure,
};

const MESSAGE: &[u8] = b"ed448 test message";

/// The length of `R`, the encoded point that a signature starts with. The scalar `S` follows.
const R_LEN: usize = 57;

/// The base point B of RFC 8032 section 5.2, encoded; copied from `tests/ed448.rs`.
const BASE_POINT: &str = concat!(
    "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c7887",
    "4098a36c7373ea4b62c7c9563720768824bcb66e71463f6900"
);

#[test]
fn backends_agree_on_crafted_vectors() {
    for vector in CRAFTED {
        let expected = if vector.valid {
            Verdict::Valid
        } else {
            Verdict::Invalid
        };
        assert_backends_agree(
            vector.case,
            &decode(vector.key),
            &decode(vector.message),
            &decode(vector.signature),
            expected,
        );
    }
}

#[test]
fn backends_agree_on_valid_and_malformed_inputs() {
    let mut rng = ChaCha20Rng::seed_from_u64(2);
    let key = seeded_key(&mut rng);
    let public_key = key.public_key();
    let public_key = public_key.as_bytes();
    let signature = key.sign(MESSAGE).unwrap();
    let signature = signature.as_bytes();

    assert_backends_agree("valid", public_key, MESSAGE, signature, Verdict::Valid);
    let empty = key.sign(b"").unwrap();
    let empty = empty.as_bytes();
    assert_backends_agree(
        "empty message, signed",
        public_key,
        b"",
        empty,
        Verdict::Valid,
    );
    for vector in RFC8032_VALID {
        assert_rfc8032_vector(&vector, Verdict::Valid);
    }
    // Signed under the context "foo", so not under the empty one.
    assert_rfc8032_vector(&RFC8032_1_OCTET_WITH_CONTEXT, Verdict::Invalid);

    // Each changes one of the key, the message and the signature of `valid`.
    let reject = |case: &str, key: &[u8], message: &[u8], signature: &[u8]| {
        assert_backends_agree(case, key, message, signature, Verdict::Invalid)
    };
    let with_signature = |case: &str, bad: &[u8]| reject(case, public_key, MESSAGE, bad);
    let with_message = |case: &str, bad: &[u8]| reject(case, public_key, bad, signature);
    let with_key = |case: &str, bad: &[u8]| reject(case, bad, MESSAGE, signature);

    // Bytes 0 and 28 are in R, 57 and 85 in S. Byte 56 holds only the sign bit of R, and byte
    // 113 is zero in every S below L.
    for index in [0, 28, 56, 57, 85, 113] {
        let case = format!("bit flipped in byte {index} of the signature");
        with_signature(&case, &flipped(signature, index));
    }
    with_signature("sign bit of R flipped", &sign_flipped(signature));
    with_signature("signature of the empty message", empty);
    with_signature("all-zero signature", &[0; Ed448Signature::LEN]);
    with_message("bit flipped in the message", &flipped(MESSAGE, 0));
    with_message("message replaced by the empty one", b"");
    for index in [0, 28, 56] {
        let case = format!("bit flipped in byte {index} of the key");
        with_key(&case, &flipped(public_key, index));
    }
    with_key("sign bit of the key flipped", &sign_flipped(public_key));
    let other = seeded_key(&mut rng).public_key();
    with_key("key of another secret", other.as_bytes());
    with_key("all-zero key", &[0; Ed448PubKey::LEN]);
}

/// `verify` runs the small-order key check in front of the backend of its build. Under each of
/// the four small-order keys the forgery R = B, S = 1 is refused through either backend, though
/// the cofactored check alone accepts it under the two keys of order 4.
#[test]
fn verify_refuses_small_order_keys_in_front_of_either_backend() {
    let mut forgery = [0; Ed448Signature::LEN];
    forgery[..R_LEN].copy_from_slice(&decode(BASE_POINT));
    forgery[R_LEN] = 1;
    let forgery = Ed448Signature::try_from(&forgery[..]).unwrap();
    let backends: [(&str, Backend); 2] = [("OpenSSL", ossl::verify), ("pure", pure::verify)];

    for key in SMALL_ORDER_KEYS {
        let key = Ed448PubKey::try_from(&key[..]).unwrap();
        for (backend, verify) in backends {
            for message in [b"" as &[u8], MESSAGE] {
                let result = key.verify_with(verify, message, &forgery);
                assert!(
                    matches!(result, Err(Error::InvalidSignature)),
                    "{key}, {backend}: the forgery gave {result:?}"
                );
            }
        }
    }
}

/// Behind the small-order key check, both backends still give one verdict on every crafted
/// vector, and it is the verdict of `verify` in this build.
#[test]
fn verify_with_either_backend_agrees_on_crafted_vectors() {
    for vector in CRAFTED {
        let key = Ed448PubKey::try_from(&decode(vector.key)[..]).unwrap();
        let message = decode(vector.message);
        let signature = Ed448Signature::try_from(&decode(vector.signature)[..]).unwrap();
        let openssl = key.verify_with(ossl::verify, &message, &signature);
        let pure = key.verify_with(pure::verify, &message, &signature);
        let public = key.verify(&message, &signature);
        for (path, result) in [("OpenSSL", &openssl), ("pure", &pure), ("verify", &public)] {
            assert!(
                result.is_ok() || matches!(result, Err(Error::InvalidSignature)),
                "{}: {path} gave {result:?}",
                vector.case
            );
        }
        assert_eq!(
            (openssl.is_ok(), pure.is_ok()),
            (public.is_ok(), public.is_ok()),
            "{}: the paths disagree",
            vector.case
        );
    }
}

/// Honest signatures under random keys and messages, then random corruptions of each. OpenSSL's
/// verdict on a corruption is the expected one: a corruption may leave a signature valid, for
/// example when it sets a byte to the value it had.
#[test]
fn backends_agree_on_random_signatures_and_corruptions() {
    let mut rng = ChaCha20Rng::seed_from_u64(3);
    let signed: Vec<Signed> = (0..32).map(|_| Signed::random(&mut rng)).collect();

    for (index, honest) in signed.iter().enumerate() {
        let case = format!("honest signature {index}");
        honest.assert_backends_agree(&case, Verdict::Valid);
        for round in 0..16 {
            let corruption = Corruption::ALL[round % Corruption::ALL.len()];
            let (corrupted, change) = corruption.apply(&signed, index, &mut rng);
            let case = format!("signature {index}, corruption {round}: {change}");
            let expected = corrupted.openssl_verdict(&case);
            corrupted.assert_backends_agree(&case, expected);
        }
    }
}

/// `crrl` is an Ed448 implementation independent of OpenSSL. Both derive the same public key from
/// a secret and make the same signature, since Ed448 signing is deterministic, and each backend
/// accepts the other's signature.
#[test]
fn openssl_and_crrl_sign_alike_and_verify_each_other() {
    let mut rng = ChaCha20Rng::seed_from_u64(4);
    let long: Vec<u8> = (0..=u8::MAX).cycle().take(1000).collect();
    let messages: [&[u8]; 4] = [b"", b"a", MESSAGE, &long];

    for index in 0..8 {
        let secret = seeded_secret(&mut rng);
        let key = Ed448PrivKey::try_from(&secret[..]).unwrap();
        let public_key = key.public_key();
        let crrl_key = crrl::ed448::PrivateKey::from_seed(&secret);
        assert_eq!(
            crrl_key.public_key.encode().as_slice(),
            public_key.as_bytes(),
            "secret {index}: the public keys differ"
        );

        for message in messages {
            let case = format!("secret {index}, message of {} bytes", message.len());
            let openssl_signature = key.sign(message).unwrap();
            let crrl_signature = crrl_key.sign_raw(message);
            assert_eq!(
                openssl_signature.as_bytes(),
                crrl_signature.as_slice(),
                "{case}: the signatures differ"
            );
            pure::verify(&public_key, message, &openssl_signature).unwrap_or_else(|error| {
                panic!("{case}: pure rejects OpenSSL's signature: {error}")
            });
            let crrl_signature = Ed448Signature::try_from(crrl_signature.as_slice()).unwrap();
            ossl::verify(&public_key, message, &crrl_signature).unwrap_or_else(|error| {
                panic!("{case}: OpenSSL rejects crrl's signature: {error}")
            });
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Verdict {
    Valid,
    Invalid,
}

/// Asserts that OpenSSL and the pure verifier both give `expected`.
///
/// `Invalid` is exactly [`Error::InvalidSignature`], so a failure of OpenSSL itself does not pass
/// as a refused signature.
fn assert_backends_agree(
    case: &str,
    key: &[u8],
    message: &[u8],
    signature: &[u8],
    expected: Verdict,
) {
    let key = Ed448PubKey::try_from(key).unwrap();
    let signature = Ed448Signature::try_from(signature).unwrap();
    let backends = [
        ("OpenSSL", ossl::verify(&key, message, &signature)),
        ("pure", pure::verify(&key, message, &signature)),
    ];
    for (backend, result) in backends {
        let agrees = match expected {
            Verdict::Valid => result.is_ok(),
            Verdict::Invalid => matches!(result, Err(Error::InvalidSignature)),
        };
        assert!(
            agrees,
            "{case}: {backend} gave {result:?}, not {expected:?}"
        );
    }
}

/// A signed message: an honest signature, or a corruption of one.
#[derive(Clone)]
struct Signed {
    key: Vec<u8>,
    message: Vec<u8>,
    signature: Vec<u8>,
}

impl Signed {
    /// A random message of 0 to 300 bytes, signed under a random key.
    fn random(rng: &mut ChaCha20Rng) -> Self {
        let key = seeded_key(rng);
        let mut message = vec![0; rng.gen_range(0..=300)];
        rng.fill_bytes(&mut message);
        let signature = key.sign(&message).unwrap();
        Self {
            key: key.public_key().as_bytes().to_vec(),
            message,
            signature: signature.as_bytes().to_vec(),
        }
    }

    /// OpenSSL's verdict. Any error but [`Error::InvalidSignature`] fails the test.
    fn openssl_verdict(&self, case: &str) -> Verdict {
        let key = Ed448PubKey::try_from(self.key.as_slice()).unwrap();
        let signature = Ed448Signature::try_from(self.signature.as_slice()).unwrap();
        match ossl::verify(&key, &self.message, &signature) {
            Ok(()) => Verdict::Valid,
            Err(Error::InvalidSignature) => Verdict::Invalid,
            Err(error) => panic!("{case}: OpenSSL failed: {error}"),
        }
    }

    fn assert_backends_agree(&self, case: &str, expected: Verdict) {
        assert_backends_agree(case, &self.key, &self.message, &self.signature, expected);
    }
}

/// One way to change a signed message.
#[derive(Clone, Copy, Debug)]
enum Corruption {
    SignatureBit,
    KeyBit,
    MessageBit,
    SignatureByte56,
    SignatureByte113,
    KeyByte56,
    OtherR,
    RandomS,
}

impl Corruption {
    const ALL: [Self; 8] = [
        Self::SignatureBit,
        Self::KeyBit,
        Self::MessageBit,
        Self::SignatureByte56,
        Self::SignatureByte113,
        Self::KeyByte56,
        Self::OtherR,
        Self::RandomS,
    ];

    /// `signed[index]` with this corruption, and a description of what changed.
    fn apply(self, signed: &[Signed], index: usize, rng: &mut ChaCha20Rng) -> (Signed, String) {
        let mut corrupted = signed[index].clone();
        let change = match self {
            Self::SignatureBit => flip_random_bit(&mut corrupted.signature, "signature", rng),
            Self::KeyBit => flip_random_bit(&mut corrupted.key, "key", rng),
            Self::MessageBit if corrupted.message.is_empty() => {
                let byte: u8 = rng.r#gen();
                corrupted.message.push(byte);
                format!("byte {byte:#04x} appended to the empty message")
            },
            Self::MessageBit => flip_random_bit(&mut corrupted.message, "message", rng),
            Self::SignatureByte56 => {
                set_random_byte(&mut corrupted.signature, 56, "signature", rng)
            },
            Self::SignatureByte113 => {
                set_random_byte(&mut corrupted.signature, 113, "signature", rng)
            },
            Self::KeyByte56 => set_random_byte(&mut corrupted.key, 56, "key", rng),
            Self::OtherR => {
                let other = (index + rng.gen_range(1..signed.len())) % signed.len();
                corrupted.signature[..R_LEN].copy_from_slice(&signed[other].signature[..R_LEN]);
                format!("R replaced by R of signature {other}")
            },
            Self::RandomS => {
                rng.fill_bytes(&mut corrupted.signature[R_LEN..]);
                "S replaced by random bytes".to_string()
            },
        };
        (corrupted, change)
    }
}

fn flip_random_bit(bytes: &mut [u8], name: &str, rng: &mut ChaCha20Rng) -> String {
    let index = rng.gen_range(0..bytes.len());
    let bit = rng.gen_range(0..8);
    bytes[index] ^= 1 << bit;
    format!("bit {bit} of {name} byte {index} flipped")
}

fn set_random_byte(bytes: &mut [u8], index: usize, name: &str, rng: &mut ChaCha20Rng) -> String {
    let value: u8 = rng.r#gen();
    let old = std::mem::replace(&mut bytes[index], value);
    format!("{name} byte {index} set from {old:#04x} to {value:#04x}")
}

/// A test vector of RFC 8032 section 7.4, copied from `tests/ed448.rs`.
struct Rfc8032Vector {
    case: &'static str,
    public: &'static str,
    message: &'static str,
    signature: &'static str,
}

fn assert_rfc8032_vector(vector: &Rfc8032Vector, expected: Verdict) {
    assert_backends_agree(
        vector.case,
        &decode(vector.public),
        &decode(vector.message),
        &decode(vector.signature),
        expected,
    );
}

/// "-----TEST blank" and "-----TEST 1 octet".
const RFC8032_VALID: [Rfc8032Vector; 2] = [
    Rfc8032Vector {
        case: "RFC 8032 blank",
        public: concat!(
            "5fd7449b59b461fd2ce787ec616ad46a",
            "1da1342485a70e1f8a0ea75d80e96778",
            "edf124769b46c7061bd6783df1e50f6c",
            "d1fa1abeafe8256180"
        ),
        message: "",
        signature: concat!(
            "533a37f6bbe457251f023c0d88f976ae",
            "2dfb504a843e34d2074fd823d41a591f",
            "2b233f034f628281f2fd7a22ddd47d78",
            "28c59bd0a21bfd3980ff0d2028d4b18a",
            "9df63e006c5d1c2d345b925d8dc00b41",
            "04852db99ac5c7cdda8530a113a0f4db",
            "b61149f05a7363268c71d95808ff2e65",
            "2600"
        ),
    },
    Rfc8032Vector {
        case: "RFC 8032 1 octet",
        public: concat!(
            "43ba28f430cdff456ae531545f7ecd0a",
            "c834a55d9358c0372bfa0c6c6798c086",
            "6aea01eb00742802b8438ea4cb82169c",
            "235160627b4c3a9480"
        ),
        message: "03",
        signature: concat!(
            "26b8f91727bd62897af15e41eb43c377",
            "efb9c610d48f2335cb0bd0087810f435",
            "2541b143c4b981b7e18f62de8ccdf633",
            "fc1bf037ab7cd779805e0dbcc0aae1cb",
            "cee1afb2e027df36bc04dcecbf154336",
            "c19f0af7e0a6472905e799f1953d2a0f",
            "f3348ab21aa4adafd1d234441cf807c0",
            "3a00"
        ),
    },
];

/// "-----TEST 1 octet (with context)": the 1-octet message signed under the context "foo".
const RFC8032_1_OCTET_WITH_CONTEXT: Rfc8032Vector = Rfc8032Vector {
    case: "RFC 8032 1 octet with the context \"foo\", verified under the empty context",
    public: concat!(
        "43ba28f430cdff456ae531545f7ecd0a",
        "c834a55d9358c0372bfa0c6c6798c086",
        "6aea01eb00742802b8438ea4cb82169c",
        "235160627b4c3a9480"
    ),
    message: "03",
    signature: concat!(
        "d4f8f6131770dd46f40867d6fd5d5055",
        "de43541f8c5e35abbcd001b32a89f7d2",
        "151f7647f11d8ca2ae279fb842d60721",
        "7fce6e042f6815ea000c85741de5c8da",
        "1144a6a1aba7f96de42505d7a7298524",
        "fda538fccbbb754f578c1cad10d54d0d",
        "5428407e85dcbc98a49155c13764e66c",
        "3c00"
    ),
};

fn seeded_secret(rng: &mut ChaCha20Rng) -> [u8; Ed448PrivKey::LEN] {
    let mut secret = [0; Ed448PrivKey::LEN];
    rng.fill_bytes(&mut secret);
    secret
}

fn seeded_key(rng: &mut ChaCha20Rng) -> Ed448PrivKey {
    Ed448PrivKey::try_from(&seeded_secret(rng)[..]).unwrap()
}

fn decode(text: &str) -> Vec<u8> {
    hex::decode(text).unwrap()
}

fn flipped(bytes: &[u8], index: usize) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[index] ^= 0x01;
    bytes
}

/// `bytes` with the sign bit of the point they start with flipped: the top bit of byte 56.
fn sign_flipped(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[R_LEN - 1] ^= 0x80;
    bytes
}
