//! Ed448 keys and signatures: pure Ed448 of RFC 8032 under the empty context string.
//!
//! The tests check the RFC's test vectors, what `verify` rejects, the lengths each type takes,
//! and the `TaggedBase64`, serde, `Display` and `Debug` forms. The vectors at the end of the file
//! are copied from RFC 8032 sections 7.4 and 7.5, one string per line of hex in the RFC.

use std::{collections::HashSet, fmt::Debug, hash::Hash};

use alloy_primitives::hex;
use bincode::Options;
use hotshot_types::{
    ed448::{Ed448PrivKey, Ed448PubKey, Ed448Signature, Error},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use tagged_base64::TaggedBase64;

const PUBLIC_KEY_TAG: &str = "ED448_VER_KEY";
const SECRET_KEY_TAG: &str = "ED448_SIGNING_KEY";
const SIGNATURE_TAG: &str = "ED448_SIG";

/// The order of the Ed448 base point, little-endian:
/// L = 2^446 - 13818066809895115352007386748515426880336692474882178609894547503885.
const L: [u8; 57] = [
    0xf3, 0x44, 0x58, 0xab, 0x92, 0xc2, 0x78, 0x23, 0x55, 0x8f, 0xc5, 0x8d, 0x72, 0xc2, 0x6c, 0x21,
    0x90, 0x36, 0xd6, 0xae, 0x49, 0xdb, 0x4e, 0xc4, 0xe9, 0x23, 0xca, 0x7c, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f, 0x00,
];

/// The y-coordinate p - 1 of the point (0, -1), little-endian with a clear sign bit, where
/// p = 2^448 - 2^224 - 1.
const P_MINUS_ONE: &str = "fefffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffffffffffffffffffffffffffffffffffffffff00";

/// The base point B of RFC 8032 section 5.2, encoded.
const BASE_POINT: &str = "14fa30f25b790898adc8d74e2c13bdfdc4397ce61cffd33ad7c2a0051e9c78874098a36c7373ea4b62c7c9563720768824bcb66e71463f6900";

const MESSAGE: &[u8] = b"a message to sign";

#[test]
fn rfc8032_blank() {
    assert_vector(&BLANK);
}

#[test]
fn rfc8032_1_octet() {
    assert_vector(&OCTETS_1);
}

#[test]
fn rfc8032_11_octets() {
    assert_vector(&OCTETS_11);
}

#[test]
fn rfc8032_12_octets() {
    assert_vector(&OCTETS_12);
}

#[test]
fn rfc8032_13_octets() {
    assert_vector(&OCTETS_13);
}

#[test]
fn rfc8032_64_octets() {
    assert_vector(&OCTETS_64);
}

#[test]
fn rfc8032_256_octets() {
    assert_vector(&OCTETS_256);
}

#[test]
fn rfc8032_1023_octets() {
    assert_vector(&OCTETS_1023);
}

/// The vector was signed under the context "foo", so the empty context neither accepts its
/// signature nor makes it. Its key and message are those of "1 octet", whose signature the
/// empty context makes.
#[test]
fn rfc8032_vector_with_a_context_does_not_verify() {
    let vector = &OCTETS_1_WITH_CONTEXT;

    let result = vector
        .public_key()
        .verify(&vector.message(), &vector.signature());
    assert_invalid(result, "the vector's signature");

    let signature = vector.secret_key().sign(&vector.message()).unwrap();
    assert_ne!(signature.as_bytes(), vector.signature_bytes());
    assert_eq!(signature.as_bytes(), OCTETS_1.signature_bytes());
}

/// Ed448ph signs a hash of the message, under another domain separator than pure Ed448.
#[test]
fn rfc8032_ed448ph_vectors_do_not_verify() {
    for (name, vector) in [
        ("TEST abc", &PH_ABC),
        ("TEST abc (with context)", &PH_ABC_WITH_CONTEXT),
    ] {
        let result = vector
            .public_key()
            .verify(&vector.message(), &vector.signature());
        assert_invalid(result, name);
    }
}

#[test]
fn generated_key_signs_and_its_public_key_verifies() {
    let secret = Ed448PrivKey::generate().unwrap();

    let signature = secret.sign(MESSAGE).unwrap();
    secret.public_key().verify(MESSAGE, &signature).unwrap();
}

#[test]
fn generated_keys_differ() {
    let first = Ed448PrivKey::generate().unwrap();
    let second = Ed448PrivKey::generate().unwrap();

    assert_ne!(*first.to_bytes(), *second.to_bytes());
    assert_ne!(first, second);
    assert_ne!(first.public_key(), second.public_key());
}

/// RFC 8032 hashes the secret key before it uses it, so it has no invalid secret keys.
#[test]
fn any_57_bytes_are_a_secret_key() {
    for byte in [0x00_u8, 0xff] {
        let secret = Ed448PrivKey::try_from([byte; 57].as_slice())
            .unwrap_or_else(|error| panic!("{byte:#04x}: {error}"));

        let signature = secret.sign(MESSAGE).unwrap();
        secret
            .public_key()
            .verify(MESSAGE, &signature)
            .unwrap_or_else(|error| panic!("{byte:#04x}: {error}"));
    }
}

#[test]
fn verify_rejects_the_key_of_another_secret() {
    let result = OCTETS_256
        .public_key()
        .verify(&OCTETS_64.message(), &OCTETS_64.signature());
    assert_invalid(result, "the key of another secret");
}

#[test]
fn verify_rejects_a_flipped_bit_in_the_message() {
    let public = OCTETS_64.public_key();
    let signature = OCTETS_64.signature();

    for index in [0, 63] {
        let mut message = OCTETS_64.message();
        message[index] ^= 1;
        assert_invalid(
            public.verify(&message, &signature),
            &format!("message byte {index}"),
        );
    }
}

#[test]
fn verify_rejects_an_empty_message_when_another_was_signed() {
    let result = OCTETS_64.public_key().verify(&[], &OCTETS_64.signature());
    assert_invalid(result, "the empty message");
}

/// Byte 0 is in R, the point; bytes 57 and 113 are the first and the last of S, the scalar.
#[test]
fn verify_rejects_a_flipped_bit_in_the_signature() {
    let public = OCTETS_64.public_key();

    for index in [0, 57, 113] {
        let mut bytes = OCTETS_64.signature_bytes();
        bytes[index] ^= 1;
        let signature = Ed448Signature::try_from(bytes.as_slice()).unwrap();
        assert_invalid(
            public.verify(&OCTETS_64.message(), &signature),
            &format!("signature byte {index}"),
        );
    }
}

#[test]
fn verify_rejects_an_all_zero_signature() {
    let signature = Ed448Signature::try_from([0_u8; 114].as_slice()).unwrap();

    let result = OCTETS_64
        .public_key()
        .verify(&OCTETS_64.message(), &signature);
    assert_invalid(result, "the all-zero signature");
}

#[test]
fn verify_rejects_an_all_zero_public_key() {
    let public = Ed448PubKey::try_from([0_u8; 57].as_slice()).unwrap();

    let result = public.verify(&OCTETS_64.message(), &OCTETS_64.signature());
    assert_invalid(result, "the all-zero public key");
}

/// Without bit 455, 57 bytes of 0xff are a y-coordinate of at least p, which RFC 8032 section
/// 5.2.3 does not decode.
#[test]
fn verify_rejects_a_public_key_that_encodes_no_point() {
    let public = Ed448PubKey::try_from([0xff_u8; 57].as_slice()).unwrap();

    let result = public.verify(&OCTETS_64.message(), &OCTETS_64.signature());
    assert_invalid(result, "57 bytes of 0xff");
}

/// S + L is S modulo L, but RFC 8032 section 5.2.7 takes only an S below L.
#[test]
fn verify_rejects_a_signature_whose_s_is_not_below_l() {
    let mut bytes = OCTETS_64.signature_bytes();
    let s_plus_l = add_little_endian(&bytes[57..], &L);
    bytes[57..].copy_from_slice(&s_plus_l);
    let signature = Ed448Signature::try_from(bytes.as_slice()).unwrap();

    let result = OCTETS_64
        .public_key()
        .verify(&OCTETS_64.message(), &signature);
    assert_invalid(result, "S + L");
}

/// The four points of order 1, 2 or 4. Under a key of such small order, one signature verifies
/// for every message: R = B and S = 1, since verification multiplies by the cofactor 4.
#[test]
fn verify_rejects_the_public_keys_of_small_order() {
    let mut identity = [0; 57];
    identity[0] = 1;
    let minus_one = hex::decode(P_MINUS_ONE).unwrap();
    let mut x_is_one = [0; 57];
    x_is_one[56] = 0x80;
    let keys = [
        ("(0, 1)", identity.to_vec()),
        ("(0, -1)", minus_one),
        ("(1, 0)", x_is_one.to_vec()),
        ("(-1, 0)", [0; 57].to_vec()),
    ];
    let mut signature = hex::decode(BASE_POINT).unwrap();
    signature.push(1);
    signature.resize(114, 0);
    let signature = Ed448Signature::try_from(signature.as_slice()).unwrap();

    for (point, key) in keys {
        let public = Ed448PubKey::try_from(key.as_slice()).unwrap();
        for message in [MESSAGE, b"another message".as_slice()] {
            let result = public.verify(message, &signature);
            assert_invalid(result, &format!("R = B, S = 1 under the key {point}"));
        }
    }
}

/// The other encodings of the small-order points: a y-coordinate of p or more, which stands for
/// y - p, and the sign bit set where x = 0. RFC 8032 section 5.2.3 decodes none of them. `verify`
/// lists only the canonical encodings, so it relies on the backend to refuse these.
#[test]
fn verify_rejects_the_non_canonical_encodings_of_small_order_points() {
    let minus_one = hex::decode(P_MINUS_ONE).unwrap();
    let mut p = minus_one.clone();
    p[0] = 0xff;
    let mut p_plus_one = vec![0; 57];
    p_plus_one[28..56].fill(0xff);
    let mut identity = vec![0; 57];
    identity[0] = 1;
    let with_sign_bit = |key: &[u8]| {
        let mut key = key.to_vec();
        key[56] |= 0x80;
        key
    };
    let keys = [
        ("y = p, which stands for (-1, 0)", p.clone()),
        ("y = p and the sign bit, for (1, 0)", with_sign_bit(&p)),
        ("y = p + 1, which stands for (0, 1)", p_plus_one.clone()),
        ("y = p + 1 and the sign bit", with_sign_bit(&p_plus_one)),
        ("y = 1 and the sign bit", with_sign_bit(&identity)),
        ("y = p - 1 and the sign bit", with_sign_bit(&minus_one)),
    ];
    let signature = base_point_signature();

    for (encoding, key) in keys {
        let public = Ed448PubKey::try_from(key.as_slice()).unwrap();
        for message in [MESSAGE, b"another message".as_slice()] {
            let result = public.verify(message, &signature);
            assert_invalid(result, &format!("R = B, S = 1 under the key {encoding}"));
        }
    }
}

#[test]
fn public_key_of_a_wrong_length_is_rejected() {
    assert_wrong_lengths_rejected::<Ed448PubKey>(PUBLIC_KEY_TAG, "public key", 57);
}

#[test]
fn secret_key_of_a_wrong_length_is_rejected() {
    assert_wrong_lengths_rejected::<Ed448PrivKey>(SECRET_KEY_TAG, "secret key", 57);
}

#[test]
fn signature_of_a_wrong_length_is_rejected() {
    assert_wrong_lengths_rejected::<Ed448Signature>(SIGNATURE_TAG, "signature", 114);
}

#[test]
fn public_key_bytes_round_trip() {
    let bytes = OCTETS_64.public_bytes();
    let key = Ed448PubKey::try_from(bytes.as_slice()).unwrap();

    assert_eq!(key.as_bytes(), bytes);
    assert_eq!(Ed448PubKey::try_from(key.as_bytes()).unwrap(), key);
}

#[test]
fn secret_key_bytes_round_trip() {
    let bytes = OCTETS_64.secret_bytes();
    let key = Ed448PrivKey::try_from(bytes.as_slice()).unwrap();

    let round_trip = key.to_bytes();
    assert_eq!(*round_trip, bytes);
    let parsed = Ed448PrivKey::try_from(round_trip.as_slice()).unwrap();
    assert_eq!(parsed, key);
    assert_eq!(parsed.public_key(), key.public_key());
}

#[test]
fn signature_bytes_round_trip() {
    let bytes = OCTETS_64.signature_bytes();
    let signature = Ed448Signature::try_from(bytes.as_slice()).unwrap();

    assert_eq!(signature.as_bytes(), bytes);
    assert_eq!(
        Ed448Signature::try_from(signature.as_bytes()).unwrap(),
        signature
    );
}

#[test]
fn public_key_tagged_base64_form() {
    let bytes = OCTETS_64.public_bytes();
    let key = Ed448PubKey::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(PUBLIC_KEY_TAG, &bytes).unwrap();

    assert_eq!(TaggedBase64::from(&key), expected);
    assert_eq!(TaggedBase64::from(key), expected);
    assert_eq!(Ed448PubKey::try_from(&expected).unwrap(), key);
}

#[test]
fn secret_key_tagged_base64_form() {
    let bytes = OCTETS_64.secret_bytes();
    let key = Ed448PrivKey::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(SECRET_KEY_TAG, &bytes).unwrap();

    assert_eq!(key.to_tagged_base64(), expected);
    assert_eq!(Ed448PrivKey::try_from(&expected).unwrap(), key);
}

#[test]
fn signature_tagged_base64_form() {
    let bytes = OCTETS_64.signature_bytes();
    let signature = Ed448Signature::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(SIGNATURE_TAG, &bytes).unwrap();

    assert_eq!(TaggedBase64::from(&signature), expected);
    assert_eq!(TaggedBase64::from(signature.clone()), expected);
    assert_eq!(Ed448Signature::try_from(&expected).unwrap(), signature);
}

#[test]
fn public_key_serde_is_its_tagged_base64() {
    let bytes = OCTETS_64.public_bytes();
    let key = Ed448PubKey::try_from(bytes.as_slice()).unwrap();

    assert_serde_is(&key, &TaggedBase64::new(PUBLIC_KEY_TAG, &bytes).unwrap());
}

#[test]
fn signature_serde_is_its_tagged_base64() {
    let bytes = OCTETS_64.signature_bytes();
    let signature = Ed448Signature::try_from(bytes.as_slice()).unwrap();

    assert_serde_is(
        &signature,
        &TaggedBase64::new(SIGNATURE_TAG, &bytes).unwrap(),
    );
}

#[test]
fn public_key_under_another_tag_is_rejected() {
    let key = OCTETS_64.public_key();

    for other in [SECRET_KEY_TAG, SIGNATURE_TAG, "BLS_VER_KEY"] {
        let value = TaggedBase64::new(other, key.as_bytes()).unwrap();
        assert_tag_error(Ed448PubKey::try_from(&value), PUBLIC_KEY_TAG, other);
    }
}

#[test]
fn secret_key_under_another_tag_is_rejected() {
    let key = OCTETS_64.secret_key();

    for other in [PUBLIC_KEY_TAG, SIGNATURE_TAG, "BLS_SIGNING_KEY"] {
        let value = TaggedBase64::new(other, &key.to_bytes()).unwrap();
        assert_tag_error(Ed448PrivKey::try_from(&value), SECRET_KEY_TAG, other);
    }
}

#[test]
fn signature_under_another_tag_is_rejected() {
    let signature = OCTETS_64.signature();

    for other in [PUBLIC_KEY_TAG, SECRET_KEY_TAG, "BLS_SIG"] {
        let value = TaggedBase64::new(other, signature.as_bytes()).unwrap();
        assert_tag_error(Ed448Signature::try_from(&value), SIGNATURE_TAG, other);
    }
}

#[test]
fn serde_does_not_take_a_signature_for_a_public_key_or_the_reverse() {
    let key = OCTETS_64.public_key();
    let signature = OCTETS_64.signature();

    let json = serde_json::to_string(&signature).unwrap();
    assert!(
        serde_json::from_str::<Ed448PubKey>(&json).is_err(),
        "{json}"
    );
    let json = serde_json::to_string(&key).unwrap();
    assert!(
        serde_json::from_str::<Ed448Signature>(&json).is_err(),
        "{json}"
    );

    let bytes = bincode_opts().serialize(&signature).unwrap();
    assert!(bincode_opts().deserialize::<Ed448PubKey>(&bytes).is_err());
    let bytes = bincode_opts().serialize(&key).unwrap();
    assert!(
        bincode_opts()
            .deserialize::<Ed448Signature>(&bytes)
            .is_err()
    );
}

#[test]
fn public_key_display_and_debug_are_its_tagged_base64() {
    let bytes = OCTETS_64.public_bytes();
    let key = Ed448PubKey::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(PUBLIC_KEY_TAG, &bytes)
        .unwrap()
        .to_string();

    assert_eq!(key.to_string(), expected);
    assert_eq!(format!("{key:?}"), expected);
}

#[test]
fn signature_debug_is_its_tagged_base64() {
    let bytes = OCTETS_64.signature_bytes();
    let signature = Ed448Signature::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(SIGNATURE_TAG, &bytes)
        .unwrap()
        .to_string();

    assert_eq!(format!("{signature:?}"), expected);
}

#[test]
fn secret_key_debug_shows_the_public_key_but_not_the_secret() {
    let secret = OCTETS_64.secret_bytes();
    let key = Ed448PrivKey::try_from(secret.as_slice()).unwrap();
    let debug = format!("{key:?}");

    let public = TaggedBase64::new(PUBLIC_KEY_TAG, &OCTETS_64.public_bytes()).unwrap();
    assert!(debug.contains(&public.to_string()), "{debug}");

    let tagged = TaggedBase64::new(SECRET_KEY_TAG, &secret)
        .unwrap()
        .to_string();
    let (_, base64) = tagged.split_once('~').unwrap();
    for (form, shown) in [
        ("hex", hex::encode(&secret)),
        ("upper-case hex", hex::encode_upper(&secret)),
        ("TaggedBase64", tagged.clone()),
        ("base64", base64.to_owned()),
        ("byte list", format!("{secret:?}")),
    ] {
        assert!(!debug.contains(&shown), "the secret as {form}: {debug}");
    }
}

#[test]
fn public_keys_from_equal_bytes_are_equal_and_hash_alike() {
    assert_equal_and_hash_alike(
        OCTETS_64.public_key(),
        OCTETS_64.public_key(),
        OCTETS_256.public_key(),
    );
}

#[test]
fn secret_keys_from_equal_bytes_are_equal_and_hash_alike() {
    assert_equal_and_hash_alike(
        OCTETS_64.secret_key(),
        OCTETS_64.secret_key(),
        OCTETS_256.secret_key(),
    );
}

#[test]
fn signatures_from_equal_bytes_are_equal_and_hash_alike() {
    assert_equal_and_hash_alike(
        OCTETS_64.signature(),
        OCTETS_64.signature(),
        OCTETS_256.signature(),
    );
}

/// Checks a vector of pure Ed448 under the empty context: its secret key gives its public key
/// and its signature, and its public key verifies its signature.
fn assert_vector(vector: &Vector) {
    let secret = vector.secret_key();

    assert_eq!(secret.public_key().as_bytes(), vector.public_bytes());
    assert_eq!(secret.public_key(), vector.public_key());
    let signature = secret.sign(&vector.message()).unwrap();
    assert_eq!(signature.as_bytes(), vector.signature_bytes());
    vector
        .public_key()
        .verify(&vector.message(), &vector.signature())
        .unwrap();
}

/// Checks that `verify` rejected a signature as invalid, and not for another reason.
fn assert_invalid(result: Result<(), Error>, case: &str) {
    assert!(
        matches!(result, Err(Error::InvalidSignature)),
        "{case}: {result:?}"
    );
}

/// Checks that `T` takes no bytes of 0, `len - 1` or `len + 1` bytes, raw or under `tag`, and
/// that its error names the `kind` of value, `len` and the length it got.
fn assert_wrong_lengths_rejected<T>(tag: &str, kind: &str, len: usize)
where
    T: Debug
        + for<'a> TryFrom<&'a [u8], Error = Error>
        + for<'a> TryFrom<&'a TaggedBase64, Error = Error>,
{
    for actual in [0, len - 1, len + 1] {
        let bytes = vec![1_u8; actual];
        let tagged = TaggedBase64::new(tag, &bytes).unwrap();

        for (form, result) in [
            ("bytes", <T as TryFrom<&[u8]>>::try_from(bytes.as_slice())),
            ("tagged", <T as TryFrom<&TaggedBase64>>::try_from(&tagged)),
        ] {
            let error = result.unwrap_err();
            assert_eq!(
                length_error(&error),
                Some((kind, len, actual)),
                "{actual} {form}: {error:?}"
            );
        }
    }
}

/// The kind of value of a length error, the length it expected and the length it got.
fn length_error(error: &Error) -> Option<(&'static str, usize, usize)> {
    match *error {
        Error::PublicKeyLength { expected, actual } => Some(("public key", expected, actual)),
        Error::SecretKeyLength { expected, actual } => Some(("secret key", expected, actual)),
        Error::SignatureLength { expected, actual } => Some(("signature", expected, actual)),
        _ => None,
    }
}

/// Checks that `result` is the error of a value under the tag `actual` where `expected` belongs.
fn assert_tag_error<T: Debug>(result: Result<T, Error>, expected: &str, actual: &str) {
    let error = result.unwrap_err();
    assert!(
        matches!(&error, Error::Tag { expected: e, actual: a } if *e == expected && a == actual),
        "{actual}: {error:?}"
    );
}

/// Checks that `value` serializes as `expected` does, in JSON and in bincode, and back.
fn assert_serde_is<T>(value: &T, expected: &TaggedBase64)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let json = serde_json::to_string(value).unwrap();
    assert_eq!(json, serde_json::to_string(expected).unwrap());
    assert_eq!(json, format!("\"{expected}\""));
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value);

    let bytes = bincode_opts().serialize(value).unwrap();
    assert_eq!(bytes, bincode_opts().serialize(expected).unwrap());
    assert_eq!(&bincode_opts().deserialize::<T>(&bytes).unwrap(), value);
}

/// Checks that `first` and `second` are equal and hash alike, and that `other` differs.
fn assert_equal_and_hash_alike<T: Eq + Hash + Debug>(first: T, second: T, other: T) {
    assert_eq!(first, second);
    assert_ne!(first, other);
    let set: HashSet<T> = [first, second, other].into_iter().collect();
    assert_eq!(set.len(), 2);
}

/// `a + b`, both little-endian and of one length, in that length.
fn add_little_endian(a: &[u8], b: &[u8]) -> Vec<u8> {
    assert_eq!(a.len(), b.len());
    let mut carry = 0;
    let sum = a
        .iter()
        .zip(b)
        .map(|(x, y)| {
            let digit = u16::from(*x) + u16::from(*y) + carry;
            carry = digit >> 8;
            digit as u8
        })
        .collect();
    assert_eq!(carry, 0, "the sum does not fit");
    sum
}

/// The signature R = B, S = 1, which every key of order 4 takes for every message.
fn base_point_signature() -> Ed448Signature {
    let mut signature = hex::decode(BASE_POINT).unwrap();
    signature.push(1);
    signature.resize(114, 0);
    Ed448Signature::try_from(signature.as_slice()).unwrap()
}

/// A test vector of RFC 8032: its values in hex, as the RFC prints them.
struct Vector {
    secret: &'static str,
    public: &'static str,
    message: &'static str,
    signature: &'static str,
}

impl Vector {
    fn secret_bytes(&self) -> Vec<u8> {
        hex::decode(self.secret).unwrap()
    }

    fn public_bytes(&self) -> Vec<u8> {
        hex::decode(self.public).unwrap()
    }

    fn message(&self) -> Vec<u8> {
        hex::decode(self.message).unwrap()
    }

    fn signature_bytes(&self) -> Vec<u8> {
        hex::decode(self.signature).unwrap()
    }

    fn secret_key(&self) -> Ed448PrivKey {
        Ed448PrivKey::try_from(self.secret_bytes().as_slice()).unwrap()
    }

    fn public_key(&self) -> Ed448PubKey {
        Ed448PubKey::try_from(self.public_bytes().as_slice()).unwrap()
    }

    fn signature(&self) -> Ed448Signature {
        Ed448Signature::try_from(self.signature_bytes().as_slice()).unwrap()
    }
}

/// RFC 8032 section 7.4, "Blank" (Ed448).
const BLANK: Vector = Vector {
    secret: concat!(
        "6c82a562cb808d10d632be89c8513ebf",
        "6c929f34ddfa8c9f63c9960ef6e348a3",
        "528c8a3fcc2f044e39a3fc5b94492f8f",
        "032e7549a20098f95b"
    ),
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
};

/// RFC 8032 section 7.4, "1 octet" (Ed448).
const OCTETS_1: Vector = Vector {
    secret: concat!(
        "c4eab05d357007c632f3dbb48489924d",
        "552b08fe0c353a0d4a1f00acda2c463a",
        "fbea67c5e8d2877c5e3bc397a659949e",
        "f8021e954e0a12274e"
    ),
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
};

/// RFC 8032 section 7.4, "1 octet (with context)" (Ed448, context 666f6f, "foo").
const OCTETS_1_WITH_CONTEXT: Vector = Vector {
    secret: concat!(
        "c4eab05d357007c632f3dbb48489924d",
        "552b08fe0c353a0d4a1f00acda2c463a",
        "fbea67c5e8d2877c5e3bc397a659949e",
        "f8021e954e0a12274e"
    ),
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

/// RFC 8032 section 7.4, "11 octets" (Ed448).
const OCTETS_11: Vector = Vector {
    secret: concat!(
        "cd23d24f714274e744343237b93290f5",
        "11f6425f98e64459ff203e8985083ffd",
        "f60500553abc0e05cd02184bdb89c4cc",
        "d67e187951267eb328"
    ),
    public: concat!(
        "dcea9e78f35a1bf3499a831b10b86c90",
        "aac01cd84b67a0109b55a36e9328b1e3",
        "65fce161d71ce7131a543ea4cb5f7e9f",
        "1d8b00696447001400"
    ),
    message: "0c3e544074ec63b0265e0c",
    signature: concat!(
        "1f0a8888ce25e8d458a21130879b840a",
        "9089d999aaba039eaf3e3afa090a09d3",
        "89dba82c4ff2ae8ac5cdfb7c55e94d5d",
        "961a29fe0109941e00b8dbdeea6d3b05",
        "1068df7254c0cdc129cbe62db2dc957d",
        "bb47b51fd3f213fb8698f064774250a5",
        "028961c9bf8ffd973fe5d5c206492b14",
        "0e00"
    ),
};

/// RFC 8032 section 7.4, "12 octets" (Ed448).
const OCTETS_12: Vector = Vector {
    secret: concat!(
        "258cdd4ada32ed9c9ff54e63756ae582",
        "fb8fab2ac721f2c8e676a72768513d93",
        "9f63dddb55609133f29adf86ec9929dc",
        "cb52c1c5fd2ff7e21b"
    ),
    public: concat!(
        "3ba16da0c6f2cc1f30187740756f5e79",
        "8d6bc5fc015d7c63cc9510ee3fd44adc",
        "24d8e968b6e46e6f94d19b945361726b",
        "d75e149ef09817f580"
    ),
    message: "64a65f3cdedcdd66811e2915",
    signature: concat!(
        "7eeeab7c4e50fb799b418ee5e3197ff6",
        "bf15d43a14c34389b59dd1a7b1b85b4a",
        "e90438aca634bea45e3a2695f1270f07",
        "fdcdf7c62b8efeaf00b45c2c96ba457e",
        "b1a8bf075a3db28e5c24f6b923ed4ad7",
        "47c3c9e03c7079efb87cb110d3a99861",
        "e72003cbae6d6b8b827e4e6c143064ff",
        "3c00"
    ),
};

/// RFC 8032 section 7.4, "13 octets" (Ed448).
const OCTETS_13: Vector = Vector {
    secret: concat!(
        "7ef4e84544236752fbb56b8f31a23a10",
        "e42814f5f55ca037cdcc11c64c9a3b29",
        "49c1bb60700314611732a6c2fea98eeb",
        "c0266a11a93970100e"
    ),
    public: concat!(
        "b3da079b0aa493a5772029f0467baebe",
        "e5a8112d9d3a22532361da294f7bb381",
        "5c5dc59e176b4d9f381ca0938e13c6c0",
        "7b174be65dfa578e80"
    ),
    message: "64a65f3cdedcdd66811e2915e7",
    signature: concat!(
        "6a12066f55331b6c22acd5d5bfc5d712",
        "28fbda80ae8dec26bdd306743c5027cb",
        "4890810c162c027468675ecf645a8317",
        "6c0d7323a2ccde2d80efe5a1268e8aca",
        "1d6fbc194d3f77c44986eb4ab4177919",
        "ad8bec33eb47bbb5fc6e28196fd1caf5",
        "6b4e7e0ba5519234d047155ac727a105",
        "3100"
    ),
};

/// RFC 8032 section 7.4, "64 octets" (Ed448).
const OCTETS_64: Vector = Vector {
    secret: concat!(
        "d65df341ad13e008567688baedda8e9d",
        "cdc17dc024974ea5b4227b6530e339bf",
        "f21f99e68ca6968f3cca6dfe0fb9f4fa",
        "b4fa135d5542ea3f01"
    ),
    public: concat!(
        "df9705f58edbab802c7f8363cfe5560a",
        "b1c6132c20a9f1dd163483a26f8ac53a",
        "39d6808bf4a1dfbd261b099bb03b3fb5",
        "0906cb28bd8a081f00"
    ),
    message: concat!(
        "bd0f6a3747cd561bdddf4640a332461a",
        "4a30a12a434cd0bf40d766d9c6d458e5",
        "512204a30c17d1f50b5079631f64eb31",
        "12182da3005835461113718d1a5ef944"
    ),
    signature: concat!(
        "554bc2480860b49eab8532d2a533b7d5",
        "78ef473eeb58c98bb2d0e1ce488a98b1",
        "8dfde9b9b90775e67f47d4a1c3482058",
        "efc9f40d2ca033a0801b63d45b3b722e",
        "f552bad3b4ccb667da350192b61c508c",
        "f7b6b5adadc2c8d9a446ef003fb05cba",
        "5f30e88e36ec2703b349ca229c267083",
        "3900"
    ),
};

/// RFC 8032 section 7.4, "256 octets" (Ed448).
const OCTETS_256: Vector = Vector {
    secret: concat!(
        "2ec5fe3c17045abdb136a5e6a913e32a",
        "b75ae68b53d2fc149b77e504132d3756",
        "9b7e766ba74a19bd6162343a21c8590a",
        "a9cebca9014c636df5"
    ),
    public: concat!(
        "79756f014dcfe2079f5dd9e718be4171",
        "e2ef2486a08f25186f6bff43a9936b9b",
        "fe12402b08ae65798a3d81e22e9ec80e",
        "7690862ef3d4ed3a00"
    ),
    message: concat!(
        "15777532b0bdd0d1389f636c5f6b9ba7",
        "34c90af572877e2d272dd078aa1e567c",
        "fa80e12928bb542330e8409f31745041",
        "07ecd5efac61ae7504dabe2a602ede89",
        "e5cca6257a7c77e27a702b3ae39fc769",
        "fc54f2395ae6a1178cab4738e543072f",
        "c1c177fe71e92e25bf03e4ecb72f47b6",
        "4d0465aaea4c7fad372536c8ba516a60",
        "39c3c2a39f0e4d832be432dfa9a706a6",
        "e5c7e19f397964ca4258002f7c0541b5",
        "90316dbc5622b6b2a6fe7a4abffd9610",
        "5eca76ea7b98816af0748c10df048ce0",
        "12d901015a51f189f3888145c03650aa",
        "23ce894c3bd889e030d565071c59f409",
        "a9981b51878fd6fc110624dcbcde0bf7",
        "a69ccce38fabdf86f3bef6044819de11"
    ),
    signature: concat!(
        "c650ddbb0601c19ca11439e1640dd931",
        "f43c518ea5bea70d3dcde5f4191fe53f",
        "00cf966546b72bcc7d58be2b9badef28",
        "743954e3a44a23f880e8d4f1cfce2d7a",
        "61452d26da05896f0a50da66a239a8a1",
        "88b6d825b3305ad77b73fbac0836ecc6",
        "0987fd08527c1a8e80d5823e65cafe2a",
        "3d00"
    ),
};

/// RFC 8032 section 7.4, "1023 octets" (Ed448).
const OCTETS_1023: Vector = Vector {
    secret: concat!(
        "872d093780f5d3730df7c212664b37b8",
        "a0f24f56810daa8382cd4fa3f77634ec",
        "44dc54f1c2ed9bea86fafb7632d8be19",
        "9ea165f5ad55dd9ce8"
    ),
    public: concat!(
        "a81b2e8a70a5ac94ffdbcc9badfc3feb",
        "0801f258578bb114ad44ece1ec0e799d",
        "a08effb81c5d685c0c56f64eecaef8cd",
        "f11cc38737838cf400"
    ),
    message: concat!(
        "6ddf802e1aae4986935f7f981ba3f035",
        "1d6273c0a0c22c9c0e8339168e675412",
        "a3debfaf435ed651558007db4384b650",
        "fcc07e3b586a27a4f7a00ac8a6fec2cd",
        "86ae4bf1570c41e6a40c931db27b2faa",
        "15a8cedd52cff7362c4e6e23daec0fbc",
        "3a79b6806e316efcc7b68119bf46bc76",
        "a26067a53f296dafdbdc11c77f7777e9",
        "72660cf4b6a9b369a6665f02e0cc9b6e",
        "dfad136b4fabe723d2813db3136cfde9",
        "b6d044322fee2947952e031b73ab5c60",
        "3349b307bdc27bc6cb8b8bbd7bd32321",
        "9b8033a581b59eadebb09b3c4f3d2277",
        "d4f0343624acc817804728b25ab79717",
        "2b4c5c21a22f9c7839d64300232eb66e",
        "53f31c723fa37fe387c7d3e50bdf9813",
        "a30e5bb12cf4cd930c40cfb4e1fc6225",
        "92a49588794494d56d24ea4b40c89fc0",
        "596cc9ebb961c8cb10adde976a5d602b",
        "1c3f85b9b9a001ed3c6a4d3b1437f520",
        "96cd1956d042a597d561a596ecd3d173",
        "5a8d570ea0ec27225a2c4aaff26306d1",
        "526c1af3ca6d9cf5a2c98f47e1c46db9",
        "a33234cfd4d81f2c98538a09ebe76998",
        "d0d8fd25997c7d255c6d66ece6fa56f1",
        "1144950f027795e653008f4bd7ca2dee",
        "85d8e90f3dc315130ce2a00375a318c7",
        "c3d97be2c8ce5b6db41a6254ff264fa6",
        "155baee3b0773c0f497c573f19bb4f42",
        "40281f0b1f4f7be857a4e59d416c06b4",
        "c50fa09e1810ddc6b1467baeac5a3668",
        "d11b6ecaa901440016f389f80acc4db9",
        "77025e7f5924388c7e340a732e554440",
        "e76570f8dd71b7d640b3450d1fd5f041",
        "0a18f9a3494f707c717b79b4bf75c984",
        "00b096b21653b5d217cf3565c9597456",
        "f70703497a078763829bc01bb1cbc8fa",
        "04eadc9a6e3f6699587a9e75c94e5bab",
        "0036e0b2e711392cff0047d0d6b05bd2",
        "a588bc109718954259f1d86678a579a3",
        "120f19cfb2963f177aeb70f2d4844826",
        "262e51b80271272068ef5b3856fa8535",
        "aa2a88b2d41f2a0e2fda7624c2850272",
        "ac4a2f561f8f2f7a318bfd5caf969614",
        "9e4ac824ad3460538fdc25421beec2cc",
        "6818162d06bbed0c40a387192349db67",
        "a118bada6cd5ab0140ee273204f628aa",
        "d1c135f770279a651e24d8c14d75a605",
        "9d76b96a6fd857def5e0b354b27ab937",
        "a5815d16b5fae407ff18222c6d1ed263",
        "be68c95f32d908bd895cd76207ae7264",
        "87567f9a67dad79abec316f683b17f2d",
        "02bf07e0ac8b5bc6162cf94697b3c27c",
        "d1fea49b27f23ba2901871962506520c",
        "392da8b6ad0d99f7013fbc06c2c17a56",
        "9500c8a7696481c1cd33e9b14e40b82e",
        "79a5f5db82571ba97bae3ad3e0479515",
        "bb0e2b0f3bfcd1fd33034efc6245eddd",
        "7ee2086ddae2600d8ca73e214e8c2b0b",
        "db2b047c6a464a562ed77b73d2d841c4",
        "b34973551257713b753632efba348169",
        "abc90a68f42611a40126d7cb21b58695",
        "568186f7e569d2ff0f9e745d0487dd2e",
        "b997cafc5abf9dd102e62ff66cba87"
    ),
    signature: concat!(
        "e301345a41a39a4d72fff8df69c98075",
        "a0cc082b802fc9b2b6bc503f926b65bd",
        "df7f4c8f1cb49f6396afc8a70abe6d8a",
        "ef0db478d4c6b2970076c6a0484fe76d",
        "76b3a97625d79f1ce240e7c576750d29",
        "5528286f719b413de9ada3e8eb78ed57",
        "3603ce30d8bb761785dc30dbc320869e",
        "1a00"
    ),
};

/// RFC 8032 section 7.5, "TEST abc" (Ed448ph).
const PH_ABC: Vector = Vector {
    secret: concat!(
        "833fe62409237b9d62ec77587520911e",
        "9a759cec1d19755b7da901b96dca3d42",
        "ef7822e0d5104127dc05d6dbefde69e3",
        "ab2cec7c867c6e2c49"
    ),
    public: concat!(
        "259b71c19f83ef77a7abd26524cbdb31",
        "61b590a48f7d17de3ee0ba9c52beb743",
        "c09428a131d6b1b57303d90d8132c276",
        "d5ed3d5d01c0f53880"
    ),
    message: "616263",
    signature: concat!(
        "822f6901f7480f3d5f562c592994d969",
        "3602875614483256505600bbc281ae38",
        "1f54d6bce2ea911574932f52a4e6cadd",
        "78769375ec3ffd1b801a0d9b3f4030cd",
        "433964b6457ea39476511214f97469b5",
        "7dd32dbc560a9a94d00bff07620464a3",
        "ad203df7dc7ce360c3cd3696d9d9fab9",
        "0f00"
    ),
};

/// RFC 8032 section 7.5, "TEST abc (with context)" (Ed448ph, context 666f6f, "foo").
const PH_ABC_WITH_CONTEXT: Vector = Vector {
    secret: concat!(
        "833fe62409237b9d62ec77587520911e",
        "9a759cec1d19755b7da901b96dca3d42",
        "ef7822e0d5104127dc05d6dbefde69e3",
        "ab2cec7c867c6e2c49"
    ),
    public: concat!(
        "259b71c19f83ef77a7abd26524cbdb31",
        "61b590a48f7d17de3ee0ba9c52beb743",
        "c09428a131d6b1b57303d90d8132c276",
        "d5ed3d5d01c0f53880"
    ),
    message: "616263",
    signature: concat!(
        "c32299d46ec8ff02b54540982814dce9",
        "a05812f81962b649d528095916a2aa48",
        "1065b1580423ef927ecf0af5888f90da",
        "0f6a9a85ad5dc3f280d91224ba9911a3",
        "653d00e484e2ce232521481c8658df30",
        "4bb7745a73514cdb9bf3e15784ab7128",
        "4f8d0704a608c54a6b62d97beb511d13",
        "2100"
    ),
};
