//! The wire encoding of SLH-DSA keys, signatures and certificates.
//!
//! Each of them serializes through `TaggedBase64`: a key or a signature as its `TaggedBase64`, a
//! certificate as the pair of a `TaggedBase64` of its signatures, joined end to end, and its
//! signer bits. In a binary format a `TaggedBase64` is a byte vector that holds its ark canonical
//! bytes, the block:
//!
//! ```text
//! u64 LE tag length ‖ tag ‖ u64 LE value length ‖ value ‖ checksum byte
//! ```
//!
//! These tests hold the types to that reference path, through the public conversions to and from
//! `TaggedBase64`: the same bytes in every encoder, decoding in both directions, the same verdict
//! on malformed binary input, and the same JSON. One behaviour is new: a block that declares a
//! length far beyond the input is rejected, without an attempt to allocate that length.

use std::fmt::{Debug, Display};

use alloy_primitives::U256;
use bincode::Options;
use bitvec::{bitvec, order::Lsb0, vec::BitVec};
use hotshot_types::{
    slh_dsa::{
        Certificate, CertificateParams, ParameterSet, PublicKey, SecretKey, Sha2_128f, Sha2_128s,
        Shake128f, Signature,
    },
    stake_table::StakeTableEntry,
    utils::bincode_opts,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tagged_base64::TaggedBase64;
use vbs::{BinarySerializer, version::StaticVersion};

/// The layout that the malformed inputs below are built from, checked field by field against
/// what each type writes.
#[test]
fn binary_encoding_is_a_byte_vector_of_the_tagged_base64_block() {
    let signature = signature::<Sha2_128f>();
    assert_layout(
        &bincode::serialize(&signature).unwrap(),
        Signature::<Sha2_128f>::TAG,
        signature.as_bytes(),
    );

    let key = public_key::<Sha2_128f>();
    assert_layout(
        &bincode::serialize(&key).unwrap(),
        PublicKey::<Sha2_128f>::TAG,
        key.as_bytes(),
    );

    let certificate = certificate::<Sha2_128f>(4, &[1, 2]);
    let joined: Vec<u8> = certificate
        .signatures()
        .iter()
        .flat_map(|signature| signature.as_bytes().iter().copied())
        .collect();
    let signers = bincode::serialize(&BitVec::from_bitslice(certificate.signers())).unwrap();
    let bytes = bincode::serialize(&certificate).unwrap();
    let (block, rest) = bytes.split_at(bytes.len() - signers.len());
    assert_eq!(rest, signers);
    assert_layout(block, Certificate::<Sha2_128f>::TAG, &joined);
}

#[test]
fn signature_encodes_like_its_tagged_base64() {
    assert_encodes_like_its_reference(&signature::<Sha2_128f>());
    assert_encodes_like_its_reference(&signature::<Sha2_128s>());
    assert_encodes_like_its_reference(&signature::<Shake128f>());
}

#[test]
fn public_key_encodes_like_its_tagged_base64() {
    assert_encodes_like_its_reference(&public_key::<Sha2_128f>());
    assert_encodes_like_its_reference(&public_key::<Sha2_128s>());
    assert_encodes_like_its_reference(&public_key::<Shake128f>());
}

/// With no signer, one, several, and for an empty stake table.
#[test]
fn certificate_encodes_like_its_tagged_pair() {
    for certificate in certificates::<Sha2_128f>() {
        assert_encodes_like_its_reference(&certificate);
    }
    assert_encodes_like_its_reference(&certificate::<Sha2_128s>(2, &[1]));
    assert_encodes_like_its_reference(&certificate::<Shake128f>(3, &[0, 2]));
}

/// Inside a struct, a tuple, options and vectors, as messages hold them.
#[test]
fn values_inside_containers_encode_like_reference_values_inside_them() {
    assert_encodes_like_its_reference(&nested::<Sha2_128f>());
}

#[test]
fn signature_decodes_from_its_tagged_base64_encoding() {
    assert_decodes_from_its_reference(&signature::<Sha2_128f>());
    assert_decodes_from_its_reference(&signature::<Sha2_128s>());
    assert_decodes_from_its_reference(&signature::<Shake128f>());
}

#[test]
fn public_key_decodes_from_its_tagged_base64_encoding() {
    assert_decodes_from_its_reference(&public_key::<Sha2_128f>());
    assert_decodes_from_its_reference(&public_key::<Sha2_128s>());
    assert_decodes_from_its_reference(&public_key::<Shake128f>());
}

#[test]
fn certificate_decodes_from_its_tagged_pair_encoding() {
    for certificate in certificates::<Sha2_128f>() {
        assert_decodes_from_its_reference(&certificate);
    }
    assert_decodes_from_its_reference(&certificate::<Sha2_128s>(2, &[1]));
    assert_decodes_from_its_reference(&certificate::<Shake128f>(3, &[0, 2]));
}

/// A binary from before the change reads what these types write.
#[test]
fn tagged_base64_decodes_what_a_signature_or_key_writes() {
    assert_reference_decodes(&signature::<Sha2_128f>());
    assert_reference_decodes(&signature::<Sha2_128s>());
    assert_reference_decodes(&signature::<Shake128f>());
    assert_reference_decodes(&public_key::<Sha2_128f>());
    assert_reference_decodes(&public_key::<Shake128f>());
}

#[test]
fn tagged_pair_decodes_what_a_certificate_writes() {
    for certificate in certificates::<Sha2_128f>() {
        assert_reference_decodes(&certificate);
    }
    assert_reference_decodes(&certificate::<Sha2_128s>(2, &[1]));
    assert_reference_decodes(&certificate::<Shake128f>(3, &[0, 2]));
}

#[test]
fn values_inside_containers_decode_in_both_directions() {
    let nested = nested::<Sha2_128f>();
    assert_decodes_from_its_reference(&nested);
    assert_reference_decodes(&nested);
}

#[test]
fn signature_judges_malformed_binary_like_the_reference() {
    type P = Sha2_128f;
    let signature = signature::<P>();
    let original = Block::of(&TaggedBase64::from(&signature));
    assert_eq!(Signature::<Sha2_128s>::TAG.len(), Signature::<P>::TAG.len());
    let other_tags = [
        Signature::<Sha2_128s>::TAG,
        Signature::<Shake128f>::TAG,
        PublicKey::<P>::TAG,
        "BLS_SIG",
        "",
    ];

    assert_decodes_to(&original.wrapped(), &signature);
    for (case, bytes) in malformed(&original, &[], &other_tags) {
        assert_judged_like_the_reference::<Signature<P>>(&case, &bytes);
    }
}

#[test]
fn public_key_judges_malformed_binary_like_the_reference() {
    type P = Sha2_128f;
    let key = public_key::<P>();
    let original = Block::of(&TaggedBase64::from(&key));
    assert_eq!(PublicKey::<Sha2_128s>::TAG.len(), PublicKey::<P>::TAG.len());
    let other_tags = [
        PublicKey::<Sha2_128s>::TAG,
        PublicKey::<Shake128f>::TAG,
        Signature::<P>::TAG,
        "BLS_VER_KEY",
        "BLS_SIG",
        "",
    ];

    assert_decodes_to(&original.wrapped(), &key);
    for (case, bytes) in malformed(&original, &[], &other_tags) {
        assert_judged_like_the_reference::<PublicKey<P>>(&case, &bytes);
    }
}

/// The block's mutations, followed by the certificate's own signer bits.
#[test]
fn certificate_judges_a_malformed_block_like_the_reference() {
    type P = Sha2_128f;
    let certificate = certificate::<P>(4, &[1, 2]);
    let (tagged, signers) = <(TaggedBase64, BitVec)>::from(&certificate);
    let original = Block::of(&tagged);
    let signers = bincode::serialize(&signers).unwrap();
    assert_eq!(
        Certificate::<Sha2_128s>::TAG.len(),
        Certificate::<P>::TAG.len()
    );
    let other_tags = [
        Certificate::<Sha2_128s>::TAG,
        Certificate::<Shake128f>::TAG,
        Signature::<P>::TAG,
        "BLS_SIG",
        "",
    ];

    assert_decodes_to(
        &[original.wrapped(), signers.clone()].concat(),
        &certificate,
    );
    for (case, bytes) in malformed(&original, &signers, &other_tags) {
        assert_judged_like_the_reference::<Certificate<P>>(&case, &bytes);
    }
}

/// Values that are not a whole number of signatures, signature counts that differ from the set
/// signer bits, and signer bits that are cut short.
#[test]
fn certificate_judges_wrong_signatures_or_signers_like_the_reference() {
    type P = Sha2_128f;
    let len = P::SIGNATURE_LEN;
    let (tagged, signers) = <(TaggedBase64, BitVec)>::from(&certificate::<P>(4, &[1, 2]));
    let two = tagged.value();
    let encode = |value: &[u8], signers: &BitVec| {
        let block = Block::tagged(Certificate::<P>::TAG, value).wrapped();
        [block, bincode::serialize(signers).unwrap()].concat()
    };

    for (case, value) in [
        ("half a signature", two[..len / 2].to_vec()),
        ("one and a half signatures", two[..3 * len / 2].to_vec()),
        ("two signatures less a byte", two[..2 * len - 1].to_vec()),
        ("two signatures and a byte", [&two[..], &[7]].concat()),
        ("no signature for two signers", vec![]),
        ("one signature for two signers", two[..len].to_vec()),
        (
            "three signatures for two signers",
            [&two[..], &two[..len]].concat(),
        ),
    ] {
        assert_judged_like_the_reference::<Certificate<P>>(case, &encode(&value, &signers));
    }
    for (case, other_signers) in [
        ("three set signer bits", bitvec![0, 1, 1, 1]),
        ("one set signer bit", bitvec![0, 0, 1, 0]),
        ("no signer bits", BitVec::new()),
        ("two other set signer bits", bitvec![1, 0, 0, 0, 0, 0, 0, 1]),
    ] {
        assert_judged_like_the_reference::<Certificate<P>>(case, &encode(&two, &other_signers));
    }
    let whole = encode(&two, &signers);
    let block_len = whole.len() - bincode::serialize(&signers).unwrap().len();
    for cut in [
        block_len,
        block_len + 8,
        (block_len + whole.len()) / 2,
        whole.len() - 1,
    ] {
        let case = format!("signer bits cut after {} bytes", cut - block_len);
        assert_judged_like_the_reference::<Certificate<P>>(&case, &whole[..cut]);
    }
}

#[test]
fn signature_rejects_a_tag_length_of_u64_max() {
    assert_rejected::<Signature<Sha2_128f>>(&signature_declaring(Field::Tag, u64::MAX));
}

#[test]
fn signature_rejects_a_tag_length_of_2_to_the_62() {
    assert_rejected::<Signature<Sha2_128f>>(&signature_declaring(Field::Tag, 1 << 62));
}

#[test]
fn signature_rejects_a_value_length_of_u64_max() {
    assert_rejected::<Signature<Sha2_128f>>(&signature_declaring(Field::Value, u64::MAX));
}

#[test]
fn signature_rejects_a_value_length_of_2_to_the_62() {
    assert_rejected::<Signature<Sha2_128f>>(&signature_declaring(Field::Value, 1 << 62));
}

#[test]
fn public_key_rejects_a_tag_length_of_u64_max() {
    assert_rejected::<PublicKey<Sha2_128f>>(&public_key_declaring(Field::Tag, u64::MAX));
}

#[test]
fn public_key_rejects_a_value_length_of_u64_max() {
    assert_rejected::<PublicKey<Sha2_128f>>(&public_key_declaring(Field::Value, u64::MAX));
}

#[test]
fn certificate_rejects_a_tag_length_of_u64_max() {
    assert_rejected::<Certificate<Sha2_128f>>(&certificate_declaring(Field::Tag, u64::MAX));
}

#[test]
fn certificate_rejects_a_tag_length_of_2_to_the_62() {
    assert_rejected::<Certificate<Sha2_128f>>(&certificate_declaring(Field::Tag, 1 << 62));
}

#[test]
fn certificate_rejects_a_value_length_of_u64_max() {
    assert_rejected::<Certificate<Sha2_128f>>(&certificate_declaring(Field::Value, u64::MAX));
}

#[test]
fn certificate_rejects_a_value_length_of_2_to_the_62() {
    assert_rejected::<Certificate<Sha2_128f>>(&certificate_declaring(Field::Value, 1 << 62));
}

#[test]
fn json_of_a_signature_or_key_is_its_tagged_base64_string() {
    let signature = signature::<Sha2_128f>();
    let tagged = TaggedBase64::from(&signature).to_string();
    assert!(tagged.starts_with("SLH_DSA_SHA2_128F_SIG~"));
    assert!(serde_json::to_value(&signature).unwrap() == tagged);
    assert!(serde_json::to_string(&signature).unwrap() == format!("\"{tagged}\""));

    let key = public_key::<Shake128f>();
    let tagged = TaggedBase64::from(&key).to_string();
    assert!(tagged.starts_with("SLH_DSA_SHAKE_128F_VER_KEY~"));
    assert_eq!(serde_json::to_value(key).unwrap(), tagged);
    assert_eq!(
        serde_json::to_string(&key).unwrap(),
        format!("\"{tagged}\"")
    );
}

#[test]
fn json_of_a_certificate_is_its_tagged_pair() {
    for certificate in certificates::<Sha2_128f>() {
        let (tagged, signers) = <(TaggedBase64, BitVec)>::from(&certificate);
        assert!(
            serde_json::to_value(&certificate).unwrap() == json!([tagged.to_string(), signers])
        );
        // A `serde_json::Value` sorts the keys of the signer bits, so the text is built by hand.
        let signers = serde_json::to_string(&signers).unwrap();
        let text = format!("[\"{tagged}\",{signers}]");
        assert!(serde_json::to_string(&certificate).unwrap() == text);
    }
}

#[test]
fn json_round_trips() {
    assert_json_round_trips(&signature::<Sha2_128f>());
    assert_json_round_trips(&signature::<Shake128f>());
    assert_json_round_trips(&public_key::<Sha2_128f>());
    for certificate in certificates::<Sha2_128f>() {
        assert_json_round_trips(&certificate);
    }
    assert_json_round_trips(&nested::<Sha2_128f>());
}

#[test]
fn json_judges_malformed_input_like_the_reference() {
    type P = Sha2_128f;
    let signature = signature::<P>();
    let text = TaggedBase64::from(&signature).to_string();
    let other_set = TaggedBase64::new(Signature::<Shake128f>::TAG, signature.as_bytes()).unwrap();
    let mut corrupted = text.clone().into_bytes();
    let middle = corrupted.len() / 2;
    corrupted[middle] = if corrupted[middle] == b'A' {
        b'B'
    } else {
        b'A'
    };
    let corrupted = String::from_utf8(corrupted).unwrap();

    for (case, json) in [
        ("unchanged", json!(text)),
        ("another parameter set's tag", json!(other_set.to_string())),
        ("a corrupted value", json!(corrupted)),
        ("no delimiter", json!(text.replace('~', ""))),
        ("an empty string", json!("")),
        ("a number", json!(7)),
        ("an array", json!([text])),
    ] {
        assert_json_judged_like_the_reference::<Signature<P>>(case, &json);
    }

    let (tagged, signers) = <(TaggedBase64, BitVec)>::from(&certificate::<P>(4, &[1, 2]));
    let signature_tag = TaggedBase64::new(Signature::<P>::TAG, &tagged.value()).unwrap();
    for (case, json) in [
        ("unchanged", json!([tagged.to_string(), signers])),
        (
            "a signature's tag",
            json!([signature_tag.to_string(), signers]),
        ),
        (
            "other signer bits",
            json!([tagged.to_string(), bitvec![1, 1]]),
        ),
        ("no signer bits", json!([tagged.to_string()])),
        ("a bare string", json!(tagged.to_string())),
    ] {
        assert_json_judged_like_the_reference::<Certificate<P>>(case, &json);
    }
}

/// A type under test, with the reference value it encodes like.
trait Wire: Serialize + DeserializeOwned + PartialEq + Debug + Clone {
    type Reference: Serialize + DeserializeOwned + PartialEq + Debug;

    fn reference(&self) -> Self::Reference;

    fn from_reference(reference: Self::Reference) -> Result<Self, String>;
}

impl<P: ParameterSet> Wire for Signature<P> {
    type Reference = TaggedBase64;

    fn reference(&self) -> TaggedBase64 {
        TaggedBase64::from(self)
    }

    fn from_reference(reference: TaggedBase64) -> Result<Self, String> {
        Self::try_from(&reference).map_err(display)
    }
}

impl<P: ParameterSet> Wire for PublicKey<P> {
    type Reference = TaggedBase64;

    fn reference(&self) -> TaggedBase64 {
        TaggedBase64::from(self)
    }

    fn from_reference(reference: TaggedBase64) -> Result<Self, String> {
        Self::try_from(&reference).map_err(display)
    }
}

impl<P: ParameterSet> Wire for Certificate<P> {
    type Reference = Pair;

    fn reference(&self) -> Pair {
        Pair::from(self)
    }

    fn from_reference(reference: Pair) -> Result<Self, String> {
        Self::try_from(reference).map_err(display)
    }
}

impl<P: ParameterSet> Wire for Nested<Signature<P>, PublicKey<P>, Certificate<P>> {
    type Reference = Nested<TaggedBase64, TaggedBase64, Pair>;

    fn reference(&self) -> Self::Reference {
        self.clone()
            .try_map::<_, _, _, String>(
                |signature| Ok(signature.reference()),
                |key| Ok(key.reference()),
                |certificate| Ok(certificate.reference()),
            )
            .unwrap()
    }

    fn from_reference(reference: Self::Reference) -> Result<Self, String> {
        reference.try_map(
            Signature::from_reference,
            PublicKey::from_reference,
            Certificate::from_reference,
        )
    }
}

/// The reference value of a certificate.
type Pair = (TaggedBase64, BitVec);

/// Signatures, keys and certificates inside a struct, a tuple, options and vectors, as messages
/// hold them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Nested<S, K, C> {
    view: u64,
    vote: (S, K, u64),
    signature: Option<S>,
    no_signature: Option<S>,
    certificate: Option<C>,
    signatures: Vec<S>,
    certificates: Vec<C>,
    keys: Vec<K>,
    no_keys: Vec<K>,
}

impl<S, K, C> Nested<S, K, C> {
    /// The same shape around other values.
    fn try_map<S2, K2, C2, E>(
        self,
        s: impl Fn(S) -> Result<S2, E>,
        k: impl Fn(K) -> Result<K2, E>,
        c: impl Fn(C) -> Result<C2, E>,
    ) -> Result<Nested<S2, K2, C2>, E> {
        Ok(Nested {
            view: self.view,
            vote: (s(self.vote.0)?, k(self.vote.1)?, self.vote.2),
            signature: self.signature.map(&s).transpose()?,
            no_signature: self.no_signature.map(&s).transpose()?,
            certificate: self.certificate.map(&c).transpose()?,
            signatures: self
                .signatures
                .into_iter()
                .map(&s)
                .collect::<Result<_, _>>()?,
            certificates: self
                .certificates
                .into_iter()
                .map(&c)
                .collect::<Result<_, _>>()?,
            keys: self.keys.into_iter().map(&k).collect::<Result<_, _>>()?,
            no_keys: self.no_keys.into_iter().map(&k).collect::<Result<_, _>>()?,
        })
    }
}

/// `value` and its reference value encode to the same bytes in every encoder, and to the same
/// `serde_json::Value`.
fn assert_encodes_like_its_reference<T: Wire>(value: &T) {
    let reference = value.reference();
    for encoder in Encoder::ALL {
        let ours = encoder.encode(value);
        let theirs = encoder.encode(&reference);
        let first_difference = ours.iter().zip(&theirs).position(|(a, b)| a != b);
        assert!(
            ours == theirs,
            "{encoder:?}: {} bytes, the reference {} bytes, first difference at \
             {first_difference:?}",
            ours.len(),
            theirs.len(),
        );
    }
    assert!(
        serde_json::to_value(value).unwrap() == serde_json::to_value(&reference).unwrap(),
        "serde_json::Value differs from the reference's"
    );
}

/// `value` decodes from its reference value's encoding, in every encoder and every way to
/// decode.
fn assert_decodes_from_its_reference<T: Wire>(value: &T) {
    let reference = value.reference();
    for encoder in Encoder::ALL {
        let bytes = encoder.encode(&reference);
        for (way, decoded) in encoder.decode_each_way::<T>(&bytes) {
            assert_eq!(decoded.as_ref(), Ok(value), "{encoder:?} from a {way}");
        }
    }
}

/// The reference path decodes `value`'s encoding, in every encoder and every way to decode, to
/// `value`'s reference value, and converts that back to `value`.
fn assert_reference_decodes<T: Wire>(value: &T) {
    let reference = value.reference();
    for encoder in Encoder::ALL {
        let bytes = encoder.encode(value);
        for (way, decoded) in encoder.decode_each_way::<T::Reference>(&bytes) {
            let decoded =
                decoded.unwrap_or_else(|error| panic!("{encoder:?} from a {way}: {error}"));
            assert!(
                decoded == reference,
                "{encoder:?} from a {way}: another reference value"
            );
            assert_eq!(
                T::from_reference(decoded).as_ref(),
                Ok(value),
                "{encoder:?} from a {way}"
            );
        }
    }
}

/// `bytes` decode to `expected` with the two bincode configurations in use.
fn assert_decodes_to<T: Wire>(bytes: &[u8], expected: &T) {
    for (decoder, decoded) in slice_decodings::<T>(bytes) {
        assert_eq!(decoded.as_ref(), Ok(expected), "{decoder}");
    }
}

/// Decodes `bytes` as `T` and through `T`'s reference path, with the two bincode configurations
/// in use, and checks that both accept or both reject, and that they accept the same value.
fn assert_judged_like_the_reference<T: Wire>(case: &str, bytes: &[u8]) {
    let ours = slice_decodings::<T>(bytes);
    let theirs = slice_decodings::<T::Reference>(bytes);
    for ((decoder, ours), (_, theirs)) in ours.into_iter().zip(theirs) {
        assert_same_verdict(&format!("{case}, {decoder}"), ours, theirs);
    }
}

/// The JSON form of [`assert_judged_like_the_reference`], from a string and from a value.
fn assert_json_judged_like_the_reference<T: Wire>(case: &str, json: &Value) {
    let text = json.to_string();
    let ours = serde_json::from_str::<T>(&text).map_err(display);
    let theirs = serde_json::from_str::<T::Reference>(&text).map_err(display);
    assert_same_verdict(&format!("{case}, from a string"), ours, theirs);

    let ours = serde_json::from_value::<T>(json.clone()).map_err(display);
    let theirs = serde_json::from_value::<T::Reference>(json.clone()).map_err(display);
    assert_same_verdict(&format!("{case}, from a value"), ours, theirs);
}

/// This type and the reference path both accept, the same value, or both reject.
fn assert_same_verdict<T: Wire>(
    what: &str,
    ours: Result<T, String>,
    theirs: Result<T::Reference, String>,
) {
    match (ours, theirs.and_then(T::from_reference)) {
        (Ok(ours), Ok(theirs)) => assert_eq!(ours, theirs, "{what}"),
        (Err(_), Err(_)) => {},
        (ours, theirs) => panic!(
            "{what}: this type {}, the reference {}",
            verdict(&ours),
            verdict(&theirs)
        ),
    }
}

/// Every bincode decoder in use rejects `bytes`, from a slice and from a reader.
fn assert_rejected<T: DeserializeOwned + Debug>(bytes: &[u8]) {
    for encoder in [Encoder::Bincode, Encoder::BincodeOpts] {
        for (way, decoded) in encoder.decode_each_way::<T>(bytes) {
            assert!(
                decoded.is_err(),
                "{encoder:?} from a {way} accepted {decoded:?}"
            );
        }
    }
}

fn assert_json_round_trips<T: Wire>(value: &T) {
    let text = serde_json::to_string(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&text).unwrap(), value);
    let pretty = serde_json::to_string_pretty(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&pretty).unwrap(), value);
    let json = serde_json::to_value(value).unwrap();
    assert_eq!(&serde_json::from_value::<T>(json).unwrap(), value);
}

/// Checks that `bytes` is the block of `tag` and `value` inside a bincode byte vector, field by
/// field.
fn assert_layout(bytes: &[u8], tag: &str, value: &[u8]) {
    let (outer_len, block) = bytes.split_at(8);
    assert_eq!(outer_len, (block.len() as u64).to_le_bytes());
    let (tag_len, rest) = block.split_at(8);
    assert_eq!(tag_len, (tag.len() as u64).to_le_bytes());
    let (written_tag, rest) = rest.split_at(tag.len());
    assert_eq!(written_tag, tag.as_bytes());
    let (value_len, rest) = rest.split_at(8);
    assert_eq!(value_len, (value.len() as u64).to_le_bytes());
    let (written_value, checksum) = rest.split_at(value.len());
    assert!(written_value == value, "the value differs");
    assert_eq!(checksum.len(), 1);
    // The builder of the malformed inputs writes the same bytes.
    assert!(Block::tagged(tag, value).wrapped() == bytes);
}

/// Malformed binary encodings built from `original`, the block of a valid value, each with a
/// name. `suffix` is what follows the block in the value's encoding, and `other_tags` are tags
/// the value must not be read under.
///
/// No declared length is more than a few bytes beyond the bytes that follow it: today's
/// reference decoder allocates a declared length before it reads the bytes.
fn malformed(original: &Block, suffix: &[u8], other_tags: &[&str]) -> Vec<(String, Vec<u8>)> {
    let mut cases = changed_fields(original, suffix, other_tags);
    cases.extend(cut_blocks(original, suffix));
    cases.extend(wrong_outer_lengths(original, suffix));
    cases
}

/// `original` with one field changed: the tag, the checksum, the value or its length, or bytes
/// added after the checksum or after the encoding.
fn changed_fields(original: &Block, suffix: &[u8], other_tags: &[&str]) -> Vec<(String, Vec<u8>)> {
    let tag = String::from_utf8(original.tag.clone()).unwrap();
    let value = &original.value;
    let encode = |block: Block| [block.wrapped(), suffix.to_vec()].concat();
    let changed = |change: fn(&mut Block)| {
        let mut block = original.clone();
        change(&mut block);
        encode(block)
    };

    let other_tags = other_tags.iter().map(|other| {
        let case = format!("the tag {other:?}");
        (case, encode(Block::tagged(other, value)))
    });
    let cases = [
        (
            "a tag that is not UTF-8",
            changed(|block| block.tag[0] = 0xff),
        ),
        ("a tag with a '~'", changed(|block| block.tag[0] = b'~')),
        ("another checksum", changed(|block| block.checksum ^= 0x01)),
        (
            "a byte after the checksum",
            changed(|block| block.trailing = vec![0]),
        ),
        (
            "64 bytes after the checksum",
            changed(|block| block.trailing = vec![7; 64]),
        ),
        (
            "a value length one short",
            changed(|block| block.value_len -= 1),
        ),
        (
            "a value length one long",
            changed(|block| block.value_len += 1),
        ),
        (
            "a value one byte short",
            encode(Block::tagged(&tag, &value[..value.len() - 1])),
        ),
        (
            "a value one byte long",
            encode(Block::tagged(&tag, &[&value[..], &[7]].concat())),
        ),
        (
            "a byte after the encoding",
            [encode(original.clone()), vec![0]].concat(),
        ),
    ];
    other_tags
        .chain(cases.map(|(case, bytes)| (case.to_string(), bytes)))
        .collect()
}

/// `original` cut short at each field boundary, inside each length and in the middle of the tag
/// and the value, with the outer length of what is left.
fn cut_blocks(original: &Block, suffix: &[u8]) -> Vec<(String, Vec<u8>)> {
    let block = original.to_bytes();
    let tag_end = 8 + original.tag.len();
    let value_end = tag_end + 8 + original.value.len();
    [
        ("to nothing", 0),
        ("inside the tag length", 4),
        ("after the tag length", 8),
        ("inside the tag", 8 + original.tag.len() / 2),
        ("after the tag", tag_end),
        ("inside the value length", tag_end + 4),
        ("after the value length", tag_end + 8),
        ("inside the value", tag_end + 8 + original.value.len() / 2),
        ("before the checksum", value_end),
    ]
    .into_iter()
    .map(|(case, len)| {
        let bytes = [prefixed(len as u64, &block[..len]), suffix.to_vec()].concat();
        (format!("a block cut {case}"), bytes)
    })
    .collect()
}

/// `original` whole, after an outer length that does not match it, or with the outer length cut
/// short or missing.
fn wrong_outer_lengths(original: &Block, suffix: &[u8]) -> Vec<(String, Vec<u8>)> {
    let block = original.to_bytes();
    let block_len = block.len() as u64;
    let mut cases: Vec<_> = [
        ("one short", block_len - 1),
        ("one long", block_len + 1),
        ("64 bytes long", block_len + 64),
        ("of u64::MAX", u64::MAX),
    ]
    .into_iter()
    .map(|(case, len)| {
        let bytes = [prefixed(len, &block), suffix.to_vec()].concat();
        (format!("an outer length {case}"), bytes)
    })
    .collect();
    cases.push((
        "an outer length cut short".to_string(),
        block_len.to_le_bytes()[..4].to_vec(),
    ));
    cases.push(("no bytes".to_string(), Vec::new()));
    cases
}

/// A signature's binary encoding, whose block declares `len` bytes for `field`.
fn signature_declaring(field: Field, len: u64) -> Vec<u8> {
    let tagged = TaggedBase64::from(signature::<Sha2_128f>());
    Block::of(&tagged).declaring(field, len).wrapped()
}

/// A public key's binary encoding, whose block declares `len` bytes for `field`.
fn public_key_declaring(field: Field, len: u64) -> Vec<u8> {
    let tagged = TaggedBase64::from(public_key::<Sha2_128f>());
    Block::of(&tagged).declaring(field, len).wrapped()
}

/// A certificate's binary encoding, whose block declares `len` bytes for `field`.
fn certificate_declaring(field: Field, len: u64) -> Vec<u8> {
    let (tagged, signers) = Pair::from(&certificate::<Sha2_128f>(4, &[1, 2]));
    let block = Block::of(&tagged).declaring(field, len).wrapped();
    [block, bincode::serialize(&signers).unwrap()].concat()
}

/// The ark canonical bytes of a `TaggedBase64`, field by field, so that a test can change any of
/// them.
#[derive(Clone)]
struct Block {
    tag_len: u64,
    tag: Vec<u8>,
    value_len: u64,
    value: Vec<u8>,
    checksum: u8,
    /// Bytes after the checksum.
    trailing: Vec<u8>,
}

/// A field of a block, whose declared length a test changes.
#[derive(Clone, Copy)]
enum Field {
    Tag,
    Value,
}

impl Block {
    /// The block that `TaggedBase64` writes for `tagged`.
    fn of(tagged: &TaggedBase64) -> Self {
        let checksum = *bincode::serialize(tagged).unwrap().last().unwrap();
        let tag = tagged.tag().into_bytes();
        Self {
            tag_len: tag.len() as u64,
            tag,
            value_len: tagged.value().len() as u64,
            value: tagged.value(),
            checksum,
            trailing: Vec::new(),
        }
    }

    /// The block of a well-formed `TaggedBase64`, with its checksum.
    fn tagged(tag: &str, value: &[u8]) -> Self {
        Self::of(&TaggedBase64::new(tag, value).unwrap())
    }

    fn declaring(self, field: Field, len: u64) -> Self {
        match field {
            Field::Tag => Self {
                tag_len: len,
                ..self
            },
            Field::Value => Self {
                value_len: len,
                ..self
            },
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        [
            &self.tag_len.to_le_bytes()[..],
            &self.tag,
            &self.value_len.to_le_bytes(),
            &self.value,
            &[self.checksum],
            &self.trailing,
        ]
        .concat()
    }

    /// The block as bincode writes a byte vector: after its length.
    fn wrapped(&self) -> Vec<u8> {
        let bytes = self.to_bytes();
        prefixed(bytes.len() as u64, &bytes)
    }
}

/// `bytes` after `len` as a `u64` LE, the length bincode writes before a vector.
fn prefixed(len: u64, bytes: &[u8]) -> Vec<u8> {
    [&len.to_le_bytes()[..], bytes].concat()
}

/// The encoders that put these values on the wire, into storage and into the APIs.
#[derive(Clone, Copy, Debug)]
enum Encoder {
    Bincode,
    BincodeOpts,
    Vbs,
    Json,
}

/// The versioned serializer of the wire.
type Vbs = vbs::Serializer<StaticVersion<0, 7>>;

impl Encoder {
    const ALL: [Self; 4] = [Self::Bincode, Self::BincodeOpts, Self::Vbs, Self::Json];

    fn encode<T: Serialize>(self, value: &T) -> Vec<u8> {
        match self {
            Self::Bincode => bincode::serialize(value).unwrap(),
            Self::BincodeOpts => bincode_opts().serialize(value).unwrap(),
            Self::Vbs => Vbs::serialize(value).unwrap(),
            Self::Json => serde_json::to_vec(value).unwrap(),
        }
    }

    /// Decodes `bytes` in each way this encoder offers: from a borrowed slice, from a reader, and
    /// for JSON also through a `serde_json::Value`.
    fn decode_each_way<T: DeserializeOwned>(
        self,
        bytes: &[u8],
    ) -> Vec<(&'static str, Result<T, String>)> {
        match self {
            Self::Bincode => vec![
                ("slice", bincode::deserialize(bytes).map_err(display)),
                ("reader", bincode::deserialize_from(bytes).map_err(display)),
            ],
            Self::BincodeOpts => vec![
                ("slice", bincode_opts().deserialize(bytes).map_err(display)),
                (
                    "reader",
                    bincode_opts().deserialize_from(bytes).map_err(display),
                ),
            ],
            Self::Vbs => vec![("slice", Vbs::deserialize(bytes).map_err(display))],
            Self::Json => vec![
                ("slice", serde_json::from_slice(bytes).map_err(display)),
                ("reader", serde_json::from_reader(bytes).map_err(display)),
                (
                    "value",
                    serde_json::from_slice::<Value>(bytes)
                        .and_then(serde_json::from_value)
                        .map_err(display),
                ),
            ],
        }
    }
}

/// Decodes `bytes` from a slice, with the two bincode configurations in use.
fn slice_decodings<T: DeserializeOwned>(bytes: &[u8]) -> [(&'static str, Result<T, String>); 2] {
    [
        ("bincode", bincode::deserialize(bytes).map_err(display)),
        (
            "bincode_opts",
            bincode_opts().deserialize(bytes).map_err(display),
        ),
    ]
}

fn verdict<T>(result: &Result<T, String>) -> String {
    match result {
        Ok(_) => "accepts".to_string(),
        Err(error) => format!("rejects: {error}"),
    }
}

fn display(error: impl Display) -> String {
    error.to_string()
}

const MESSAGE: &[u8] = b"slh-dsa wire format test message";

/// The key of member `index` of a test stake table.
fn secret_key<P: ParameterSet>(index: u8) -> SecretKey<P> {
    SecretKey::from_seed(&vec![index; P::SEED_LEN]).unwrap()
}

fn signature<P: ParameterSet>() -> Signature<P> {
    secret_key::<P>(0).sign(MESSAGE).unwrap()
}

fn public_key<P: ParameterSet>() -> PublicKey<P> {
    secret_key::<P>(0).public_key()
}

/// A certificate of a stake table of `members`, signed by the members at `signers`.
fn certificate<P: ParameterSet>(members: u8, signers: &[u8]) -> Certificate<P> {
    let keys: Vec<_> = (0..members).map(secret_key::<P>).collect();
    let entries: Vec<_> = keys
        .iter()
        .map(|key| StakeTableEntry {
            stake_key: key.public_key(),
            stake_amount: U256::from(1),
        })
        .collect();
    let signatures = signers
        .iter()
        .map(|&signer| {
            let index = usize::from(signer);
            (index, keys[index].sign(MESSAGE).unwrap())
        })
        .collect();
    // A zero threshold lets any signers but none assemble a certificate.
    let params = CertificateParams {
        entries: &entries,
        threshold: U256::ZERO,
    };
    Certificate::assemble(&params, &signatures).unwrap()
}

/// A certificate with no signer, for a stake table of `members`.
///
/// `assemble` and `check` refuse it, but it decodes, so its empty value still has a binary form.
fn certificate_without_signers<P: ParameterSet>(members: usize) -> Certificate<P> {
    let signatures = TaggedBase64::new(Certificate::<P>::TAG, &[]).unwrap();
    Certificate::try_from((signatures, bitvec![0; members])).unwrap()
}

/// Certificates of each shape: no signer, one, several, and an empty stake table.
fn certificates<P: ParameterSet>() -> Vec<Certificate<P>> {
    vec![
        certificate_without_signers(4),
        certificate(4, &[2]),
        certificate(4, &[0, 1, 3]),
        certificate_without_signers(0),
    ]
}

fn nested<P: ParameterSet>() -> Nested<Signature<P>, PublicKey<P>, Certificate<P>> {
    let signature = signature::<P>();
    let other = secret_key::<P>(1);
    let key = public_key::<P>();
    let certificates = certificates::<P>();
    Nested {
        view: 7,
        vote: (signature.clone(), key, 9),
        signature: Some(signature.clone()),
        no_signature: None,
        certificate: Some(certificates[2].clone()),
        signatures: vec![signature, other.sign(MESSAGE).unwrap()],
        certificates,
        keys: vec![key, other.public_key()],
        no_keys: Vec::new(),
    }
}
