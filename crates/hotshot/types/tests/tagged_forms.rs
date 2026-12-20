//! The `TaggedBase64` forms of SLH-DSA keys, signatures and certificates, of the hybrid SLH-DSA
//! and Ed448 key, signature and certificate of consensus, and of the dual and placeholder
//! consensus signatures and the dual certificate.
//!
//! Each form is a wire format: a tag that names the kind of value and its parameter set, the raw
//! bytes under it, and serde through the `TaggedBase64`, its string in JSON and its canonical
//! bytes in bincode. The tests compare each form with one built by hand with `tagged_base64`, for
//! every parameter set, and pin strings and digests for the consensus parameter set. The pinned
//! values were computed outside this crate, from the `TaggedBase64` layout: a CRC-8 checksum,
//! URL-safe base64 without padding, and the canonical bytes after a bincode length.

use std::{collections::BTreeMap, fmt::Debug};

use alloy_primitives::{U256, hex};
use bincode::Options;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_signature::{
        ConsensusDecodeError, ConsensusQc, ConsensusSignature, PLACEHOLDER_SIGNATURE_TAG,
    },
    ed448::Ed448Signature,
    hybrid::{HybridPubKey, HybridQc, HybridQcParams, HybridSignature},
    signature_key::BLSSignature,
    slh_dsa::{
        Certificate, CertificateError, CertificateParams, ConsensusParameterSet, Error,
        ParameterSet, PublicKey, SecretKey, Sha2_128f, Sha2_128s, Sha2_192f, Sha2_192s, Sha2_256f,
        Sha2_256s, Shake128f, Shake128s, Shake192f, Shake192s, Shake256f, Shake256s, Signature,
        SlhDsaPrivKey,
    },
    stake_table::StakeTableEntry,
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;

const DUAL_SIGNATURE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_ED448_SIG";
const DUAL_CERTIFICATE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_ED448_QC";

/// The root of the SLH-DSA-SHA2-128f key whose seed is the bytes 1 to 48, as
/// `openssl genpkey -algorithm SLH-DSA-SHA2-128f -pkeyopt hexseed:0102..2f30` (OpenSSL 3.5) gives
/// it.
const ROOT: [u8; 16] = [
    0xa3, 0x35, 0x6a, 0x12, 0x83, 0xac, 0x92, 0xdc, 0xae, 0x6a, 0x36, 0x96, 0x0a, 0xce, 0x26, 0x00,
];

/// The public key of RFC 8032 section 7.4, "Blank" (Ed448), the Ed448 half of the pinned hybrid
/// key.
const ED448_PUBLIC_KEY: &str = concat!(
    "5fd7449b59b461fd2ce787ec616ad46a",
    "1da1342485a70e1f8a0ea75d80e96778",
    "edf124769b46c7061bd6783df1e50f6c",
    "d1fa1abeafe8256180"
);

/// The BLS signature pinned in `data/v7/consensus_signature.json`.
const BLS_SIGNATURE: &str = "BLS_SIG~vteRkvrXB2xOkgI_rM5n4A6LXA10PxMzFnw8L74C5gwEpujEy_Es6py2bOh8xnVidMWntApsnNjJ0WoiNhFCq1E";

/// The hybrid key of the pinned SLH-DSA key and an Ed448 key: the SLH-DSA key's bytes, then the
/// Ed448 key's.
#[test]
fn consensus_public_key_forms_are_pinned() {
    const STRING: &str = "SLH_DSA_SHA2_128F_ED448_VER_KEY~ISIjJCUmJygpKissLS4vMKM1ahKDrJLcrmo2lgrOJgBf10SbWbRh_Sznh-xhatRqHaE0JIWnDh-KDqddgOlneO3xJHabRscGG9Z4PfHlD2zR-hq-r-glYYCy";
    // The length of the canonical bytes; the tag and the value, each after its length; the
    // checksum. The value is the SLH-DSA key, then the Ed448 key.
    const BINCODE: &str = concat!(
        "8900000000000000",
        "1f00000000000000",
        "534c485f4453415f534841325f313238465f45443434385f5645525f4b4559",
        "5900000000000000",
        "2122232425262728292a2b2c2d2e2f30a3356a1283ac92dcae6a36960ace2600",
        "5fd7449b59b461fd2ce787ec616ad46a1da1342485a70e1f8a0ea75d80e96778",
        "edf124769b46c7061bd6783df1e50f6cd1fa1abeafe8256180",
        "b2",
    );
    let key = HybridPubKey::try_from(hybrid_public_key_bytes().as_slice()).unwrap();

    let tagged = TaggedBase64::from(&key);
    assert_eq!(tagged.tag(), "SLH_DSA_SHA2_128F_ED448_VER_KEY");
    assert_eq!(tagged.value(), hybrid_public_key_bytes());
    assert_eq!(tagged.to_string(), STRING);
    assert_eq!(TaggedBase64::from(key), tagged);
    assert_eq!(key.to_string(), STRING);
    assert_eq!(format!("{key:?}"), STRING);
    assert_eq!(
        serde_json::to_string(&key).unwrap(),
        format!("\"{STRING}\"")
    );
    assert_eq!(hex::encode(bincode::serialize(&key).unwrap()), BINCODE);
    assert_eq!(
        hex::encode(bincode_opts().serialize(&key).unwrap()),
        BINCODE
    );

    let parsed = TaggedBase64::parse(STRING).unwrap();
    assert_eq!(HybridPubKey::try_from(&parsed).unwrap(), key);
    let json = format!("\"{STRING}\"");
    assert_eq!(serde_json::from_str::<HybridPubKey>(&json).unwrap(), key);
    let bytes = hex::decode(BINCODE).unwrap();
    assert_eq!(bincode::deserialize::<HybridPubKey>(&bytes).unwrap(), key);
}

/// The value is the key as FIPS 205 encodes it: the seed, then the root.
#[test]
fn consensus_secret_key_tagged_base64_is_pinned() {
    const STRING: &str = "SLH_DSA_SHA2_128F_SIGNING_KEY~AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyAhIiMkJSYnKCkqKywtLi8wozVqEoOsktyuajaWCs4mAFA";
    let key = SlhDsaPrivKey::from_seed(&seed()).unwrap();
    assert_eq!(key.public_key().as_bytes(), public_key_bytes());

    let tagged = key.to_tagged_base64();
    assert_eq!(tagged.tag(), "SLH_DSA_SHA2_128F_SIGNING_KEY");
    assert_eq!(tagged.value(), [seed().as_slice(), &ROOT].concat());
    assert_eq!(tagged.to_string(), STRING);

    let parsed = TaggedBase64::parse(STRING).unwrap();
    assert_eq!(SlhDsaPrivKey::try_from(&parsed).unwrap(), key);
}

/// The value is the SLH-DSA signature's bytes, then the Ed448 signature's.
#[test]
fn consensus_signature_forms_are_pinned() {
    const JSON_HEAD: &str = "\"SLH_DSA_SHA2_128F_ED448_SIG~AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGx";
    const JSON_SHA256: &str = "32ead29a3fc0bfd1b1699645098eec4315f4cc5a144b6c78a338a73c9ef498a5";
    // The length of the canonical bytes, the tag after its length, the value's length and its
    // first four bytes.
    const BINCODE_HEAD: &str = concat!(
        "5e43000000000000",
        "1b00000000000000",
        "534c485f4453415f534841325f313238465f45443434385f534947",
        "3243000000000000",
        "00010203",
    );
    const BINCODE_SHA256: &str = "39d330a1e8bef1c2e269e8e0bce84974b1893f0aa58493bab2b10d551f393976";
    let bytes = pattern(ConsensusParameterSet::SIGNATURE_LEN + Ed448Signature::LEN);
    let signature = HybridSignature::try_from(bytes.as_slice()).unwrap();

    let tagged = TaggedBase64::from(&signature);
    assert_eq!(tagged.tag(), "SLH_DSA_SHA2_128F_ED448_SIG");
    assert_eq!(tagged.value(), bytes);
    assert_eq!(TaggedBase64::from(signature.clone()), tagged);

    let json = serde_json::to_string(&signature).unwrap();
    assert!(json.starts_with(JSON_HEAD), "{}", &json[..80]);
    assert_eq!(json.len(), 22968);
    assert_eq!(sha256(json.as_bytes()), JSON_SHA256);
    let bincode = bincode::serialize(&signature).unwrap();
    assert_eq!(hex::encode(&bincode[..55]), BINCODE_HEAD);
    assert_eq!(bincode.len(), 17254);
    assert_eq!(sha256(&bincode), BINCODE_SHA256);
    assert_eq!(bincode_opts().serialize(&signature).unwrap(), bincode);

    assert_eq!(
        serde_json::from_str::<HybridSignature>(&json).unwrap(),
        signature
    );
    assert_eq!(
        bincode::deserialize::<HybridSignature>(&bincode).unwrap(),
        signature
    );
}

/// The value is the hybrid signatures joined end to end, each its SLH-DSA half and then its Ed448
/// half; the signer bits follow it.
#[test]
fn consensus_certificate_pair_is_pinned() {
    const BINCODE_SHA256: &str = "082212ff14ad4570616ec197476c3b8c1b25c7ff251de18071b90609bf087c22";
    let certificate = filler_hybrid_certificate();

    let (tagged, signers) = <(TaggedBase64, BitVec)>::from(&certificate);
    assert_eq!(tagged.tag(), "SLH_DSA_SHA2_128F_ED448_QC");
    assert_eq!(tagged.value(), filler_hybrid_signatures());
    assert_eq!(signers.as_bitslice(), bits![0, 1, 1, 0]);

    let bincode = bincode::serialize(&certificate).unwrap();
    assert_eq!(bincode.len(), 34508);
    assert_eq!(sha256(&bincode), BINCODE_SHA256);
    assert_eq!(
        bincode::deserialize::<HybridQc>(&bincode).unwrap(),
        certificate
    );
}

#[test]
fn placeholder_forms_are_pinned() {
    const STRING: &str = "PLACEHOLDER_SIG~dA";
    const BINCODE: &str = concat!(
        "2000000000000000",
        "0f00000000000000",
        "504c414345484f4c4445525f534947",
        "0000000000000000",
        "74",
    );
    let placeholder = ConsensusSignature::Placeholder;

    let tagged = TaggedBase64::from(&placeholder);
    assert_eq!(tagged.tag(), "PLACEHOLDER_SIG");
    assert_eq!(PLACEHOLDER_SIGNATURE_TAG, "PLACEHOLDER_SIG");
    assert!(tagged.value().is_empty(), "{:?}", tagged.value());
    assert_eq!(tagged.to_string(), STRING);
    assert_eq!(TaggedBase64::from(placeholder.clone()), tagged);
    let json = format!("\"{STRING}\"");
    assert_eq!(serde_json::to_string(&placeholder).unwrap(), json);
    assert_eq!(
        hex::encode(bincode::serialize(&placeholder).unwrap()),
        BINCODE
    );
    assert_eq!(
        hex::encode(bincode_opts().serialize(&placeholder).unwrap()),
        BINCODE
    );

    let parsed = TaggedBase64::parse(STRING).unwrap();
    assert_eq!(ConsensusSignature::try_from(&parsed).unwrap(), placeholder);
    assert_eq!(
        serde_json::from_str::<ConsensusSignature>(&json).unwrap(),
        placeholder
    );
    let bytes = hex::decode(BINCODE).unwrap();
    assert_eq!(
        bincode::deserialize::<ConsensusSignature>(&bytes).unwrap(),
        placeholder
    );
}

/// The value is the bytes under the BLS signature's own tag, then the hybrid signature: its
/// SLH-DSA half, then its Ed448 half.
#[test]
fn dual_signature_forms_are_pinned() {
    const JSON_HEAD: &str =
        "\"BLS_SLH_DSA_SHA2_128F_ED448_SIG~vteRkvrXB2xOkgI_rM5n4A6LXA10PxMzFnw8L74C5gwE";
    const JSON_SHA256: &str = "9a6bdd7c379ec0fa67eb147a521078425d110320e395d7ecf07e3707dc4bdcc6";
    const BINCODE_SHA256: &str = "894a6ea7d5db243eb801f22635f22c270782c27491cf1639c6a85d23dffc1fed";
    let bls = bls_signature();
    let hybrid = pattern(ConsensusParameterSet::SIGNATURE_LEN + Ed448Signature::LEN);
    let value = ConsensusSignature::Dual(bls.clone(), hybrid.as_slice().try_into().unwrap());

    let tagged = TaggedBase64::from(&value);
    assert_eq!(tagged.tag(), DUAL_SIGNATURE_TAG);
    assert_eq!(
        ConsensusParameterSet::DUAL_SIGNATURE_TAG,
        DUAL_SIGNATURE_TAG
    );
    assert_eq!(tagged.value(), [bls_bytes(&bls), hybrid].concat());
    assert_eq!(TaggedBase64::from(value.clone()), tagged);

    let json = serde_json::to_string(&value).unwrap();
    assert!(json.starts_with(JSON_HEAD), "{}", &json[..80]);
    assert_eq!(sha256(json.as_bytes()), JSON_SHA256);
    let bincode = bincode::serialize(&value).unwrap();
    assert_eq!(bincode.len(), 17322);
    assert_eq!(sha256(&bincode), BINCODE_SHA256);
    assert_eq!(bincode_opts().serialize(&value).unwrap(), bincode);

    assert_eq!(ConsensusSignature::try_from(&tagged).unwrap(), value);
    assert_eq!(
        serde_json::from_str::<ConsensusSignature>(&json).unwrap(),
        value
    );
    assert_eq!(
        bincode::deserialize::<ConsensusSignature>(&bincode).unwrap(),
        value
    );
}

/// The value is the bytes under the BLS aggregate's own tag, then the hybrid signatures joined
/// end to end, each its SLH-DSA half and then its Ed448 half; the signer bits follow it.
#[test]
fn dual_certificate_pair_is_pinned() {
    const BINCODE_SHA256: &str = "91c8ffe5a79b2c2e30b484f0fb5a1658f0c3adeb9842074e5beb158e02c38486";
    let aggregate = bls_signature();
    let qc = ConsensusQc::Dual(aggregate.clone(), filler_hybrid_certificate());
    let value = [bls_bytes(&aggregate), filler_hybrid_signatures()].concat();
    let expected = (
        TaggedBase64::new(DUAL_CERTIFICATE_TAG, &value).unwrap(),
        signers(),
    );

    assert_eq!(
        ConsensusParameterSet::DUAL_CERTIFICATE_TAG,
        DUAL_CERTIFICATE_TAG
    );
    assert_encodes_as(&qc, &expected);
    let bincode = bincode::serialize(&qc).unwrap();
    assert_eq!(bincode.len(), 34576);
    assert_eq!(sha256(&bincode), BINCODE_SHA256);
    assert_decodes_from(&expected, &qc);
}

/// A BLS signature decodes from the front of its bytes, so a byte after the BLS half would go
/// unseen if the half were not compared with the signature's own bytes.
#[test]
fn dual_signature_with_a_byte_after_its_bls_half_is_malformed() {
    let bls = bls_bytes(&bls_signature());
    let hybrid = pattern(ConsensusParameterSet::SIGNATURE_LEN + Ed448Signature::LEN);
    let tagged = TaggedBase64::new(DUAL_SIGNATURE_TAG, &[bls, vec![0], hybrid].concat()).unwrap();

    let result = ConsensusSignature::try_from(&tagged);
    assert!(
        matches!(&result, Err(ConsensusDecodeError::Malformed { tag, reason })
            if tag == DUAL_SIGNATURE_TAG && reason == "not exactly the bytes of a BLS signature"),
        "{result:?}"
    );
    assert_rejected_by_serde::<ConsensusSignature>(
        &tagged,
        "malformed BLS_SLH_DSA_SHA2_128F_ED448_SIG value: not exactly the bytes of a BLS signature",
    );
}

/// The BLS half of a dual certificate is checked as a dual signature's is: a byte after it, or
/// bytes of its length that are no curve point, are malformed.
#[test]
fn dual_certificate_whose_bls_half_is_not_exactly_a_bls_signature_is_malformed() {
    let bls = bls_bytes(&bls_signature());
    let not_a_point = vec![0xff; bls.len()];
    let bare = TaggedBase64::new("BLS_SIG", &not_a_point).unwrap();
    assert!(BLSSignature::try_from(&bare).is_err(), "a BLS signature");
    let pair_of = |half: &[u8]| {
        let value = [half, filler_hybrid_signatures().as_slice()].concat();
        (
            TaggedBase64::new(DUAL_CERTIFICATE_TAG, &value).unwrap(),
            signers(),
        )
    };

    assert_rejected_by_serde::<ConsensusQc>(
        &pair_of(&[bls.as_slice(), &[0]].concat()),
        "malformed BLS_SLH_DSA_SHA2_128F_ED448_QC value: not exactly the bytes of a BLS signature",
    );
    let pair = pair_of(&not_a_point);
    let bytes = bincode::serialize(&pair).unwrap();
    let error = bincode::deserialize::<ConsensusQc>(&bytes).unwrap_err();
    let malformed = "malformed BLS_SLH_DSA_SHA2_128F_ED448_QC value: ";
    assert!(error.to_string().starts_with(malformed), "{error}");
    let json = serde_json::to_string(&pair).unwrap();
    let error = serde_json::from_str::<ConsensusQc>(&json).unwrap_err();
    assert!(error.to_string().starts_with(malformed), "JSON: {error}");
}

/// Runs the checks of each parameter set. `$sibling` is the set whose keys and signatures have
/// the lengths of `$set`'s, so that only the tag tells the values of the two apart.
macro_rules! every_parameter_set {
    ($($module:ident: $set:ty, $name:literal, $sibling:ty;)*) => {$(
        mod $module {
            use super::*;

            #[test]
            fn public_key_forms() {
                assert_public_key_forms::<$set>($name);
            }

            #[test]
            fn signature_forms() {
                assert_signature_forms::<$set>($name);
            }

            #[test]
            fn secret_key_forms() {
                assert_secret_key_forms::<$set>($name);
            }

            #[test]
            fn certificate_forms() {
                assert_certificate_forms::<$set>($name);
            }

            #[test]
            fn public_key_under_another_tag_is_rejected() {
                assert_public_key_under_another_tag_is_rejected::<$set, $sibling>($name);
            }

            #[test]
            fn signature_under_another_tag_is_rejected() {
                assert_signature_under_another_tag_is_rejected::<$set, $sibling>($name);
            }

            #[test]
            fn secret_key_under_another_tag_is_rejected() {
                assert_secret_key_under_another_tag_is_rejected::<$set, $sibling>($name);
            }

            #[test]
            fn certificate_under_another_tag_is_rejected() {
                assert_certificate_under_another_tag_is_rejected::<$set, $sibling>($name);
            }
        }
    )*};
}

every_parameter_set! {
    sha2_128s: Sha2_128s, "SHA2_128S", Shake128s;
    sha2_128f: Sha2_128f, "SHA2_128F", Shake128f;
    sha2_192s: Sha2_192s, "SHA2_192S", Shake192s;
    sha2_192f: Sha2_192f, "SHA2_192F", Shake192f;
    sha2_256s: Sha2_256s, "SHA2_256S", Shake256s;
    sha2_256f: Sha2_256f, "SHA2_256F", Shake256f;
    shake_128s: Shake128s, "SHAKE_128S", Sha2_128s;
    shake_128f: Shake128f, "SHAKE_128F", Sha2_128f;
    shake_192s: Shake192s, "SHAKE_192S", Sha2_192s;
    shake_192f: Shake192f, "SHAKE_192F", Sha2_192f;
    shake_256s: Shake256s, "SHAKE_256S", Sha2_256s;
    shake_256f: Shake256f, "SHAKE_256F", Sha2_256f;
}

/// The key's bytes under the public key tag of the set `name`, in every form.
fn assert_public_key_forms<P: ParameterSet>(name: &str) {
    let tag = format!("SLH_DSA_{name}_VER_KEY");
    let bytes = pattern(P::PUBLIC_KEY_LEN);
    let key = PublicKey::<P>::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(&tag, &bytes).unwrap();

    assert_eq!(PublicKey::<P>::TAG, tag);
    assert_eq!(TaggedBase64::from(&key), expected);
    assert_eq!(TaggedBase64::from(key), expected);
    assert_eq!(key.to_string(), expected.to_string());
    assert_encodes_as(&key, &expected);
    assert_eq!(PublicKey::<P>::try_from(&expected).unwrap(), key);
    assert_decodes_from(&expected, &key);
}

/// The signature's bytes under the signature tag of the set `name`, in every form.
fn assert_signature_forms<P: ParameterSet>(name: &str) {
    let tag = format!("SLH_DSA_{name}_SIG");
    let bytes = pattern(P::SIGNATURE_LEN);
    let signature = Signature::<P>::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(&tag, &bytes).unwrap();

    assert_eq!(Signature::<P>::TAG, tag);
    assert_eq!(TaggedBase64::from(&signature), expected);
    assert_eq!(TaggedBase64::from(signature.clone()), expected);
    assert_encodes_as(&signature, &expected);
    assert_eq!(Signature::<P>::try_from(&expected).unwrap(), signature);
    assert_decodes_from(&expected, &signature);
}

/// The key's FIPS 205 bytes under the secret key tag of the set `name`.
fn assert_secret_key_forms<P: ParameterSet>(name: &str) {
    let tag = format!("SLH_DSA_{name}_SIGNING_KEY");
    let key = SecretKey::<P>::from_seed(&pattern(P::SEED_LEN)).unwrap();
    let expected = TaggedBase64::new(&tag, &key.to_bytes()).unwrap();

    assert_eq!(SecretKey::<P>::TAG, tag);
    assert_eq!(key.to_tagged_base64(), expected);
    assert_eq!(SecretKey::<P>::try_from(&expected).unwrap(), key);
}

/// The signatures joined end to end under the certificate tag of the set `name`, and the signer
/// bits.
fn assert_certificate_forms<P: ParameterSet>(name: &str) {
    let tag = format!("SLH_DSA_{name}_QC");
    let certificate = filler_certificate::<P>();
    let expected = (
        TaggedBase64::new(&tag, &filler_signatures::<P>()).unwrap(),
        signers(),
    );

    assert_eq!(Certificate::<P>::TAG, tag);
    assert_eq!(<(TaggedBase64, BitVec)>::from(&certificate), expected);
    assert_encodes_as(&certificate, &expected);
    assert_eq!(
        Certificate::<P>::try_from(expected.clone()).unwrap(),
        certificate
    );
    assert_decodes_from(&expected, &certificate);
}

/// The bytes of a key under the public key tag of the set `Q`, the signature tag of `P` and the
/// BLS key tag.
fn assert_public_key_under_another_tag_is_rejected<P: ParameterSet, Q: ParameterSet>(name: &str) {
    assert_eq!(P::PUBLIC_KEY_LEN, Q::PUBLIC_KEY_LEN);
    let tag = format!("SLH_DSA_{name}_VER_KEY");

    for other in [Q::PUBLIC_KEY_TAG, P::SIGNATURE_TAG, "BLS_VER_KEY"] {
        let value = TaggedBase64::new(other, &pattern(P::PUBLIC_KEY_LEN)).unwrap();

        assert_tag_error(PublicKey::<P>::try_from(&value), &tag, other);
        assert_rejected_by_serde::<PublicKey<P>>(&value, &tag_error(&tag, other));
    }
}

/// The bytes of a signature under the signature tag of the set `Q`, the public key tag of `P`
/// and the BLS signature tag.
fn assert_signature_under_another_tag_is_rejected<P: ParameterSet, Q: ParameterSet>(name: &str) {
    assert_eq!(P::SIGNATURE_LEN, Q::SIGNATURE_LEN);
    let tag = format!("SLH_DSA_{name}_SIG");

    for other in [Q::SIGNATURE_TAG, P::PUBLIC_KEY_TAG, "BLS_SIG"] {
        let value = TaggedBase64::new(other, &pattern(P::SIGNATURE_LEN)).unwrap();

        assert_tag_error(Signature::<P>::try_from(&value), &tag, other);
        assert_rejected_by_serde::<Signature<P>>(&value, &tag_error(&tag, other));
    }
}

/// The bytes of a key under the secret key tag of the set `Q`, the public key tag of `P` and the
/// BLS secret key tag.
fn assert_secret_key_under_another_tag_is_rejected<P: ParameterSet, Q: ParameterSet>(name: &str) {
    assert_eq!(P::SECRET_KEY_LEN, Q::SECRET_KEY_LEN);
    let tag = format!("SLH_DSA_{name}_SIGNING_KEY");
    let key = SecretKey::<P>::from_seed(&pattern(P::SEED_LEN)).unwrap();

    for other in [Q::SECRET_KEY_TAG, P::PUBLIC_KEY_TAG, "BLS_SIGNING_KEY"] {
        let value = TaggedBase64::new(other, &key.to_bytes()).unwrap();

        assert_tag_error(SecretKey::<P>::try_from(&value), &tag, other);
    }
}

/// The signatures of a certificate under the certificate tag of the set `Q`, the signature tag
/// of `P` and the BLS signature tag.
fn assert_certificate_under_another_tag_is_rejected<P: ParameterSet, Q: ParameterSet>(name: &str) {
    let tag = format!("SLH_DSA_{name}_QC");

    for other in [Q::CERTIFICATE_TAG, P::SIGNATURE_TAG, "BLS_SIG"] {
        let value = TaggedBase64::new(other, &filler_signatures::<P>()).unwrap();
        let pair = (value, signers());

        let error = Certificate::<P>::try_from(pair.clone()).unwrap_err();
        assert!(
            matches!(&error, CertificateError::Tag(Error::Tag { expected, actual })
                if *expected == tag && actual == other),
            "{other}: {error:?}"
        );
        assert_eq!(error.to_string(), tag_error(&tag, other));
        assert_rejected_by_serde::<Certificate<P>>(&pair, &tag_error(&tag, other));
    }
}

/// Checks that `result` is the error of a value under the tag `actual` where `expected` belongs.
fn assert_tag_error<T: Debug>(result: Result<T, Error>, expected: &str, actual: &str) {
    let error = result.unwrap_err();
    assert!(
        matches!(&error, Error::Tag { expected: e, actual: a } if *e == expected && a == actual),
        "{actual}: {error:?}"
    );
    assert_eq!(error.to_string(), tag_error(expected, actual));
}

/// The message of the error of a value under the tag `actual` where `expected` belongs.
fn tag_error(expected: &str, actual: &str) -> String {
    format!("expected the tag {expected}, got {actual}")
}

/// Checks that `value` encodes to the bytes `expected` encodes to, in every wire encoding.
fn assert_encodes_as<T: Serialize, E: Serialize>(value: &T, expected: &E) {
    assert_eq!(
        bincode::serialize(value).unwrap(),
        bincode::serialize(expected).unwrap(),
        "bincode"
    );
    assert_eq!(
        bincode_opts().serialize(value).unwrap(),
        bincode_opts().serialize(expected).unwrap(),
        "bincode_opts"
    );
    assert_eq!(
        serde_json::to_string(value).unwrap(),
        serde_json::to_string(expected).unwrap(),
        "JSON"
    );
}

/// Checks that what `encoded` encodes to decodes as `expected`, in every wire encoding.
fn assert_decodes_from<E, T>(encoded: &E, expected: &T)
where
    E: Serialize,
    T: DeserializeOwned + PartialEq + Debug,
{
    let bytes = bincode::serialize(encoded).unwrap();
    assert_eq!(
        &bincode::deserialize::<T>(&bytes).unwrap(),
        expected,
        "bincode"
    );
    let bytes = bincode_opts().serialize(encoded).unwrap();
    assert_eq!(
        &bincode_opts().deserialize::<T>(&bytes).unwrap(),
        expected,
        "bincode_opts"
    );
    let json = serde_json::to_string(encoded).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), expected, "JSON");
}

/// Checks that what `encoded` encodes to decodes as no `T`, in every wire encoding, with the error
/// `message`. JSON adds the position of the error.
fn assert_rejected_by_serde<T: DeserializeOwned + Debug>(encoded: &impl Serialize, message: &str) {
    let bytes = bincode::serialize(encoded).unwrap();
    let error = bincode::deserialize::<T>(&bytes).unwrap_err();
    assert_eq!(error.to_string(), message, "bincode");
    let bytes = bincode_opts().serialize(encoded).unwrap();
    let error = bincode_opts().deserialize::<T>(&bytes).unwrap_err();
    assert_eq!(error.to_string(), message, "bincode_opts");
    let json = serde_json::to_string(encoded).unwrap();
    let error = serde_json::from_str::<T>(&json).unwrap_err();
    assert!(error.to_string().starts_with(message), "JSON: {error}");
}

/// The certificate of signers 1 and 2 of a stake table of four, whose signatures are the filler
/// bytes 1 and 2. Nothing but a check looks into a signature, and these tests check none.
fn filler_certificate<P: ParameterSet>() -> Certificate<P> {
    let entries: Vec<_> = (0..4)
        .map(|fill| StakeTableEntry {
            stake_key: PublicKey::<P>::try_from(vec![fill; P::PUBLIC_KEY_LEN].as_slice()).unwrap(),
            stake_amount: U256::from(1),
        })
        .collect();
    let signatures = BTreeMap::from([1, 2].map(|fill| {
        let signature = Signature::<P>::try_from(vec![fill; P::SIGNATURE_LEN]).unwrap();
        (usize::from(fill), signature)
    }));
    let params = CertificateParams {
        entries: &entries,
        threshold: U256::from(2),
    };
    Certificate::assemble(&params, &signatures).unwrap()
}

/// The signatures of [`filler_certificate`], joined end to end.
fn filler_signatures<P: ParameterSet>() -> Vec<u8> {
    [vec![1; P::SIGNATURE_LEN], vec![2; P::SIGNATURE_LEN]].concat()
}

/// The hybrid certificate of signers 1 and 2 of a stake table of four, whose signatures are
/// [`filler_hybrid_signature`]s 1 and 2.
fn filler_hybrid_certificate() -> HybridQc {
    let entries: Vec<_> = (0..4)
        .map(|fill| StakeTableEntry {
            stake_key: HybridPubKey::try_from(vec![fill; HybridPubKey::LEN].as_slice()).unwrap(),
            stake_amount: U256::from(1),
        })
        .collect();
    let signatures = BTreeMap::from([1, 2].map(|fill| {
        let bytes = filler_hybrid_signature(fill);
        let signature = HybridSignature::try_from(bytes.as_slice()).unwrap();
        (usize::from(fill), signature)
    }));
    let params = HybridQcParams {
        entries: &entries,
        threshold: U256::from(2),
    };
    HybridQc::assemble(&params, &signatures).unwrap()
}

/// The signatures of [`filler_hybrid_certificate`], joined end to end.
fn filler_hybrid_signatures() -> Vec<u8> {
    [filler_hybrid_signature(1), filler_hybrid_signature(2)].concat()
}

/// A hybrid signature whose SLH-DSA half is the filler byte `fill` and whose Ed448 half is the
/// byte `fill + 2`, so the two halves differ.
fn filler_hybrid_signature(fill: u8) -> Vec<u8> {
    [
        vec![fill; ConsensusParameterSet::SIGNATURE_LEN],
        vec![fill + 2; Ed448Signature::LEN],
    ]
    .concat()
}

/// The signer bits of [`filler_certificate`].
fn signers() -> BitVec {
    bitvec![0, 1, 1, 0]
}

/// `len` bytes that count up from zero, modulo 251, so that no two nearby bytes are equal.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// The seed of the pinned SLH-DSA key: the bytes 1 to 48.
fn seed() -> Vec<u8> {
    (1..=48).collect()
}

/// `PK.seed`, the last third of the seed, then `PK.root`.
fn public_key_bytes() -> Vec<u8> {
    [&seed()[32..], &ROOT].concat()
}

/// The pinned SLH-DSA key's bytes, then the Ed448 key's.
fn hybrid_public_key_bytes() -> Vec<u8> {
    [public_key_bytes(), hex::decode(ED448_PUBLIC_KEY).unwrap()].concat()
}

fn bls_signature() -> BLSSignature {
    BLSSignature::try_from(&TaggedBase64::parse(BLS_SIGNATURE).unwrap()).unwrap()
}

/// The bytes under a BLS signature's own tag.
fn bls_bytes(signature: &BLSSignature) -> Vec<u8> {
    TaggedBase64::from(signature).value()
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
