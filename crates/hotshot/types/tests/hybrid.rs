//! Hybrid SLH-DSA + Ed448 keys, signatures and certificates: each signature is an SLH-DSA and an
//! Ed448 signature of the same labelled message, and it holds only when both halves verify.
//!
//! The tests check the label and the tags each parameter set names the scheme by, that each half
//! signs `LABEL || message`, what `verify` and `HybridQc::check` reject, and the byte,
//! `TaggedBase64`, serde, `Display` and `Debug` forms. The certificate's commitment bytes and a
//! key's light client fields are consensus rules, so they are pinned for fixed bytes, also as hex
//! computed outside this crate.

use std::{
    collections::{BTreeMap, HashSet},
    fmt::Debug,
    str::FromStr,
};

use alloy_primitives::{U256, hex};
use ark_ff::PrimeField;
use bincode::Options;
use bitvec::prelude::*;
use hotshot_types::{
    ed448::{Ed448PrivKey, Ed448PubKey, Ed448Signature},
    hybrid::{
        self, Error, HybridPrivKey, HybridPubKey, HybridQc, HybridQcError, HybridQcParams,
        HybridSignature,
    },
    light_client::{CircuitField, ToFieldsLightClientCompat},
    slh_dsa::{
        CertificateError, CertificateParams, ConsensusParameterSet, ParameterSet, Sha2_128f,
        Sha2_128s, Sha2_192f, Sha2_192s, Sha2_256f, Sha2_256s, Shake128f, Shake128s, Shake192f,
        Shake192s, Shake256f, Shake256s, SlhDsaPrivKey, SlhDsaPubKey, SlhDsaQc, SlhDsaSignature,
    },
    stake_table::StakeTableEntry,
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;

/// The bytes each half signs before the message.
const LABEL_BYTES: &[u8] = b"ESPRESSO-HYBRID-V1/SLH-DSA-SHA2-128f/Ed448/";
const PUBLIC_KEY_TAG: &str = "SLH_DSA_SHA2_128F_ED448_VER_KEY";
const SIGNATURE_TAG: &str = "SLH_DSA_SHA2_128F_ED448_SIG";
const CERTIFICATE_TAG: &str = "SLH_DSA_SHA2_128F_ED448_QC";
const SLH_DSA_CERTIFICATE_TAG: &str = "SLH_DSA_SHA2_128F_QC";

/// An SLH-DSA-SHA2-128f key, then an Ed448 key.
const PUBLIC_KEY_LEN: usize = SLH_DSA_KEY_LEN + 57;
const SLH_DSA_KEY_LEN: usize = 32;
/// `SK.seed` and `SK.prf`, the secret part of an SLH-DSA-SHA2-128f secret key.
const SLH_DSA_SECRET_LEN: usize = 32;
/// An SLH-DSA-SHA2-128f signature, then an Ed448 signature.
const SIGNATURE_LEN: usize = SLH_DSA_SIGNATURE_LEN + ED448_SIGNATURE_LEN;
const SLH_DSA_SIGNATURE_LEN: usize = 17088;
const ED448_SIGNATURE_LEN: usize = 114;

const MESSAGE: &[u8] = b"hybrid test message";
const STAKES: [u8; 4] = [3, 5, 7, 2];

#[test]
fn label_names_the_version_the_consensus_parameter_set_and_ed448() {
    assert_eq!(
        hybrid::LABEL,
        LABEL_BYTES,
        "{}",
        String::from_utf8_lossy(hybrid::LABEL)
    );
    assert_eq!(ConsensusParameterSet::HYBRID_LABEL, LABEL_BYTES);
}

/// The label names the set as FIPS 205 does, so two sets never sign the same bytes. No label is a
/// prefix of another's, so a message under one set's label never reads as one under another's.
#[test]
fn every_parameter_set_has_its_own_label() {
    let sets = sets();
    for set in &sets {
        let expected = format!("ESPRESSO-HYBRID-V1/{}/Ed448/", set.name);
        assert_eq!(set.label, expected.as_bytes(), "{}", set.name);
    }
    for first in &sets {
        for second in sets.iter().filter(|second| second.name != first.name) {
            assert!(
                !second.label.starts_with(first.label),
                "the label of {} starts with the label of {}",
                second.name,
                first.name
            );
        }
    }
    assert_eq!(
        Shake256s::HYBRID_LABEL,
        b"ESPRESSO-HYBRID-V1/SLH-DSA-SHAKE-256s/Ed448/"
    );
}

/// The tags are on the wire, so they are pinned for the set consensus signs with.
#[test]
fn consensus_tags_are_pinned() {
    assert_eq!(HybridPubKey::TAG, PUBLIC_KEY_TAG);
    assert_eq!(HybridSignature::TAG, SIGNATURE_TAG);
    assert_eq!(HybridQc::TAG, CERTIFICATE_TAG);
    assert_eq!(ConsensusParameterSet::HYBRID_PUBLIC_KEY_TAG, PUBLIC_KEY_TAG);
    assert_eq!(ConsensusParameterSet::HYBRID_SIGNATURE_TAG, SIGNATURE_TAG);
    assert_eq!(
        ConsensusParameterSet::HYBRID_CERTIFICATE_TAG,
        CERTIFICATE_TAG
    );
}

/// Each set's hybrid tags name the set as its other tags do, with `ED448` after the set.
#[test]
fn every_parameter_set_names_its_hybrid_tags_as_its_other_tags() {
    for set in sets() {
        let [public_key, signature, certificate] = set.hybrid_tags;
        let name = set.tag_name;
        assert_eq!(public_key, format!("SLH_DSA_{name}_ED448_VER_KEY"));
        assert_eq!(signature, format!("SLH_DSA_{name}_ED448_SIG"));
        assert_eq!(certificate, format!("SLH_DSA_{name}_ED448_QC"));
    }
    assert_eq!(
        Shake256s::HYBRID_PUBLIC_KEY_TAG,
        "SLH_DSA_SHAKE_256S_ED448_VER_KEY"
    );
    assert_eq!(
        Shake256s::HYBRID_SIGNATURE_TAG,
        "SLH_DSA_SHAKE_256S_ED448_SIG"
    );
    assert_eq!(
        Shake256s::HYBRID_CERTIFICATE_TAG,
        "SLH_DSA_SHAKE_256S_ED448_QC"
    );
}

/// A reader picks the scheme and the set by the tag alone, so a hybrid tag is the tag of nothing
/// else: of no other value of its set, of no Ed448 value, and of no other set.
#[test]
fn hybrid_tags_differ_from_every_other_tag_and_from_each_other() {
    let sets = sets();
    let mut taken: HashSet<&str> =
        HashSet::from([Ed448PubKey::TAG, Ed448PrivKey::TAG, Ed448Signature::TAG]);
    taken.extend(sets.iter().flat_map(|set| set.tags));

    for set in &sets {
        for tag in set.hybrid_tags {
            assert!(taken.insert(tag), "{tag} of {} is taken", set.name);
        }
    }
}

#[test]
fn secret_key_holds_its_halves_and_its_public_key_is_theirs() {
    let slh_dsa = SlhDsaPrivKey::generate().unwrap();
    let ed448 = Ed448PrivKey::generate().unwrap();

    let key = HybridPrivKey::new(slh_dsa.clone(), ed448.clone());

    assert_eq!(key.slh_dsa(), &slh_dsa);
    assert_eq!(*key.ed448().to_bytes(), *ed448.to_bytes());
    assert_eq!(
        key.public_key(),
        HybridPubKey::new(slh_dsa.public_key(), ed448.public_key())
    );
}

#[test]
fn public_key_holds_its_halves() {
    let (slh_dsa, ed448) = fixed_halves();

    let key = HybridPubKey::new(slh_dsa, ed448);

    assert_eq!(key.slh_dsa(), slh_dsa);
    assert_eq!(key.ed448(), ed448);
}

#[test]
fn generated_key_signs_and_its_public_key_verifies() {
    let key = HybridPrivKey::generate().unwrap();

    let signature = key.sign(MESSAGE).unwrap();
    key.public_key().verify(MESSAGE, &signature).unwrap();
}

#[test]
fn generated_keys_differ_in_both_halves() {
    let first = HybridPrivKey::generate().unwrap().public_key();
    let second = HybridPrivKey::generate().unwrap().public_key();

    assert_ne!(first.slh_dsa(), second.slh_dsa());
    assert_ne!(first.ed448(), second.ed448());
}

#[test]
fn public_key_bytes_are_the_slh_dsa_key_then_the_ed448_key() {
    let (slh_dsa, ed448) = fixed_halves();

    let bytes = HybridPubKey::new(slh_dsa, ed448).to_bytes();

    assert_eq!(HybridPubKey::LEN, PUBLIC_KEY_LEN);
    assert_eq!(bytes.len(), PUBLIC_KEY_LEN);
    assert_eq!(bytes.as_slice(), fixed_key_bytes().as_slice());
}

#[test]
fn public_key_parses_from_its_bytes() {
    let bytes = fixed_key_bytes();
    let (slh_dsa, ed448) = fixed_halves();

    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();

    assert_eq!(key.slh_dsa(), slh_dsa);
    assert_eq!(key.ed448(), ed448);
    assert_eq!(key, HybridPubKey::new(slh_dsa, ed448));
    assert_eq!(key.to_bytes().as_slice(), bytes.as_slice());
}

/// A plain SLH-DSA key or a plain Ed448 key is too short, and so is a key one byte short.
#[test]
fn public_key_of_a_wrong_length_is_rejected() {
    for actual in [
        0,
        SLH_DSA_KEY_LEN,
        Ed448PubKey::LEN,
        PUBLIC_KEY_LEN - 1,
        PUBLIC_KEY_LEN + 1,
    ] {
        let bytes = vec![1_u8; actual];
        let tagged = TaggedBase64::new(PUBLIC_KEY_TAG, &bytes).unwrap();

        for (form, result) in [
            ("bytes", HybridPubKey::try_from(bytes.as_slice())),
            ("tagged", HybridPubKey::try_from(&tagged)),
        ] {
            let error = result.unwrap_err();
            assert!(
                matches!(error, Error::PublicKeyLength { expected: PUBLIC_KEY_LEN, actual: a }
                    if a == actual),
                "{actual} {form}: {error:?}"
            );
        }
    }
}

#[test]
fn public_key_tagged_base64_form() {
    let bytes = fixed_key_bytes();
    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(PUBLIC_KEY_TAG, &bytes).unwrap();

    assert_eq!(TaggedBase64::from(&key), expected);
    assert_eq!(TaggedBase64::from(key), expected);
    assert_eq!(HybridPubKey::try_from(&expected).unwrap(), key);
}

/// The key's bytes under the tag of a plain SLH-DSA key, a plain Ed448 key, a hybrid signature or
/// a BLS key are no hybrid key, while under the hybrid key's tag they are.
#[test]
fn public_key_under_another_tag_is_rejected() {
    let bytes = fixed_key_bytes();
    let right = TaggedBase64::new(PUBLIC_KEY_TAG, &bytes).unwrap();
    HybridPubKey::try_from(&right).unwrap();

    for other in [
        "SLH_DSA_SHA2_128F_VER_KEY",
        Ed448PubKey::TAG,
        SIGNATURE_TAG,
        "BLS_VER_KEY",
    ] {
        let value = TaggedBase64::new(other, &bytes).unwrap();
        assert_tag_error(HybridPubKey::try_from(&value), PUBLIC_KEY_TAG, other);
    }
}

#[test]
fn public_key_display_and_debug_are_its_tagged_base64() {
    let bytes = fixed_key_bytes();
    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(PUBLIC_KEY_TAG, &bytes)
        .unwrap()
        .to_string();

    assert_eq!(key.to_string(), expected);
    assert_eq!(format!("{key:?}"), expected);
}

#[test]
fn public_key_serde_is_its_tagged_base64() {
    let bytes = fixed_key_bytes();
    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();

    assert_serde_is(&key, &TaggedBase64::new(PUBLIC_KEY_TAG, &bytes).unwrap());
}

/// Serde reads the tag: the key's bytes under a plain key's tag are no hybrid key, and a hybrid
/// key is no plain key of either half.
#[test]
fn public_key_serde_rejects_another_tag() {
    let bytes = fixed_key_bytes();
    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();

    for other in ["SLH_DSA_SHA2_128F_VER_KEY", Ed448PubKey::TAG, SIGNATURE_TAG] {
        let value = TaggedBase64::new(other, &bytes).unwrap();
        assert_does_not_deserialize_as::<HybridPubKey>(&value);
    }
    let hybrid = TaggedBase64::from(&key);
    assert_does_not_deserialize_as::<SlhDsaPubKey>(&hybrid);
    assert_does_not_deserialize_as::<Ed448PubKey>(&hybrid);
    assert_does_not_deserialize_as::<HybridSignature>(&hybrid);
}

#[test]
fn public_keys_that_differ_in_one_half_are_not_equal() {
    let slh_dsa = [1, 2].map(|fill| SlhDsaPubKey::try_from([fill; SLH_DSA_KEY_LEN].as_slice()));
    let ed448 = [3, 4].map(|fill| Ed448PubKey::try_from([fill; 57].as_slice()));
    let [slh_a, slh_b] = slh_dsa.map(Result::unwrap);
    let [ed_a, ed_b] = ed448.map(Result::unwrap);
    let key = HybridPubKey::new(slh_a, ed_a);

    assert_eq!(key, HybridPubKey::new(slh_a, ed_a));
    assert_ne!(key, HybridPubKey::new(slh_a, ed_b));
    assert_ne!(key, HybridPubKey::new(slh_b, ed_a));
    let keys: HashSet<_> = [
        key,
        HybridPubKey::new(slh_a, ed_a),
        HybridPubKey::new(slh_a, ed_b),
        HybridPubKey::new(slh_b, ed_a),
    ]
    .into();
    assert_eq!(keys.len(), 3);
}

#[test]
fn secret_keys_that_differ_in_one_half_are_not_equal() {
    let slh_dsa = SlhDsaPrivKey::generate().unwrap();
    let ed448 = Ed448PrivKey::generate().unwrap();
    let key = HybridPrivKey::new(slh_dsa.clone(), ed448.clone());

    assert_eq!(key, HybridPrivKey::new(slh_dsa.clone(), ed448.clone()));
    let other_ed448 = HybridPrivKey::new(slh_dsa, Ed448PrivKey::generate().unwrap());
    assert_ne!(key, other_ed448);
    let other_slh_dsa = HybridPrivKey::new(SlhDsaPrivKey::generate().unwrap(), ed448);
    assert_ne!(key, other_slh_dsa);
}

#[test]
fn secret_key_debug_shows_the_public_key_but_neither_secret() {
    let key = generated_key();
    let debug = format!("{key:?}");

    assert!(debug.contains(&key.public_key().to_string()), "{debug}");

    let slh_dsa = key.slh_dsa().to_bytes();
    let ed448 = key.ed448().to_bytes();
    let secrets = [
        ("SLH-DSA", &slh_dsa[..SLH_DSA_SECRET_LEN]),
        ("Ed448", &ed448[..]),
    ];
    for (half, secret) in secrets {
        for (form, shown) in [
            ("hex", hex::encode(secret)),
            ("upper-case hex", hex::encode_upper(secret)),
            ("byte list", format!("{secret:?}")),
        ] {
            assert!(
                !debug.contains(&shown),
                "the {half} secret as {form}: {debug}"
            );
        }
    }
    for tagged in [
        key.slh_dsa().to_tagged_base64(),
        key.ed448().to_tagged_base64(),
    ] {
        let tagged = tagged.to_string();
        let (_, base64) = tagged.split_once('~').unwrap();
        assert!(!debug.contains(base64), "{tagged}: {debug}");
    }
}

/// Both halves sign the label, then the message. Ed448 signing is deterministic, so the Ed448
/// half is the one signature its key makes of those bytes.
#[test]
fn each_half_signs_the_label_then_the_message() {
    let key = generated_key();

    let signature = key.sign(MESSAGE).unwrap();

    let signed = labelled(MESSAGE);
    let slh_dsa = key.slh_dsa().public_key();
    slh_dsa.verify(&signed, signature.slh_dsa()).unwrap();
    let ed448 = key.ed448().public_key();
    ed448.verify(&signed, signature.ed448()).unwrap();
    assert_eq!(signature.ed448(), &key.ed448().sign(&signed).unwrap());
}

/// A half taken out of a hybrid signature is no signature of the message on its own.
#[test]
fn neither_half_verifies_over_the_bare_message() {
    let key = generated_key();

    let signature = key.sign(MESSAGE).unwrap();

    let slh_dsa = key
        .slh_dsa()
        .public_key()
        .verify(MESSAGE, signature.slh_dsa());
    assert!(slh_dsa.is_err(), "the SLH-DSA half: {slh_dsa:?}");
    let ed448 = key.ed448().public_key().verify(MESSAGE, signature.ed448());
    assert!(ed448.is_err(), "the Ed448 half: {ed448:?}");
}

/// `verify` takes any pair of halves that sign `LABEL || message`, not only the pairs `sign`
/// makes.
#[test]
fn verify_accepts_halves_of_the_labelled_message() {
    let key = generated_key();
    let signed = labelled(MESSAGE);

    let signature = HybridSignature::new(
        key.slh_dsa().sign(&signed).unwrap(),
        key.ed448().sign(&signed).unwrap(),
    );

    key.public_key().verify(MESSAGE, &signature).unwrap();
}

#[test]
fn verify_rejects_another_message() {
    let key = generated_key();
    let signature = key.sign(MESSAGE).unwrap();

    let result = key.public_key().verify(b"another message", &signature);
    assert!(
        matches!(result, Err(Error::SlhDsa(_) | Error::Ed448(_))),
        "{result:?}"
    );
}

#[test]
fn verify_rejects_the_signature_of_another_key() {
    let signature = generated_key().sign(MESSAGE).unwrap();

    let result = generated_key().public_key().verify(MESSAGE, &signature);
    assert!(
        matches!(result, Err(Error::SlhDsa(_) | Error::Ed448(_))),
        "{result:?}"
    );
}

/// The Ed448 half is good, so the SLH-DSA half is what fails: once a signature of another
/// message, once another key's signature of this one.
#[test]
fn verify_rejects_a_bad_slh_dsa_half() {
    let key = generated_key();
    let signature = key.sign(MESSAGE).unwrap();
    let other_message = key.slh_dsa().sign(&labelled(b"another message"));
    let other_key = SlhDsaPrivKey::generate().unwrap().sign(&labelled(MESSAGE));

    for (case, half) in [
        ("another message", other_message),
        ("another key", other_key),
    ] {
        let bad = HybridSignature::new(half.unwrap(), signature.ed448().clone());
        let result = key.public_key().verify(MESSAGE, &bad);
        assert!(
            matches!(result, Err(Error::SlhDsa(_))),
            "{case}: {result:?}"
        );
    }
}

/// The SLH-DSA half is good, so the Ed448 half is what fails: once a signature of another
/// message, once another key's signature of this one.
#[test]
fn verify_rejects_a_bad_ed448_half() {
    let key = generated_key();
    let signature = key.sign(MESSAGE).unwrap();
    let other_message = key.ed448().sign(&labelled(b"another message"));
    let other_key = Ed448PrivKey::generate().unwrap().sign(&labelled(MESSAGE));

    for (case, half) in [
        ("another message", other_message),
        ("another key", other_key),
    ] {
        let bad = HybridSignature::new(signature.slh_dsa().clone(), half.unwrap());
        let result = key.public_key().verify(MESSAGE, &bad);
        assert!(matches!(result, Err(Error::Ed448(_))), "{case}: {result:?}");
    }
}

/// Plain signatures of the bare message by both halves of the key are no hybrid signature: the
/// label is required.
#[test]
fn verify_rejects_plain_signatures_of_the_bare_message() {
    let key = generated_key();

    let plain = HybridSignature::new(
        key.slh_dsa().sign(MESSAGE).unwrap(),
        key.ed448().sign(MESSAGE).unwrap(),
    );

    let result = key.public_key().verify(MESSAGE, &plain);
    assert!(
        matches!(result, Err(Error::SlhDsa(_) | Error::Ed448(_))),
        "{result:?}"
    );
}

/// A's SLH-DSA half with B's Ed448 half is a signature of neither A nor B. Under each key one
/// half is good, so the error names the other.
#[test]
fn verify_rejects_halves_swapped_between_two_signers() {
    let (a, b) = (generated_key(), generated_key());
    let (signature_a, signature_b) = (a.sign(MESSAGE).unwrap(), b.sign(MESSAGE).unwrap());

    let mixed = HybridSignature::new(signature_a.slh_dsa().clone(), signature_b.ed448().clone());

    let result = a.public_key().verify(MESSAGE, &mixed);
    assert!(
        matches!(result, Err(Error::Ed448(_))),
        "under A: {result:?}"
    );
    let result = b.public_key().verify(MESSAGE, &mixed);
    assert!(
        matches!(result, Err(Error::SlhDsa(_))),
        "under B: {result:?}"
    );
}

/// Both halves of junk fail, and the Ed448 half is checked first: it costs a fraction of an
/// SLH-DSA verification, so junk from the network is rejected before the expensive check.
#[test]
fn verify_checks_the_ed448_half_first() {
    let key = generated_key();

    let junk = filler_signature(7);

    let result = key.public_key().verify(MESSAGE, &junk);
    assert!(matches!(result, Err(Error::Ed448(_))), "{result:?}");
}

#[test]
fn signature_holds_its_halves() {
    let (slh_dsa, ed448) = filler_halves(1, 3);

    let signature = HybridSignature::new(slh_dsa.clone(), ed448.clone());

    assert_eq!(signature.slh_dsa(), &slh_dsa);
    assert_eq!(signature.ed448(), &ed448);
}

#[test]
fn signature_bytes_are_the_slh_dsa_signature_then_the_ed448_signature() {
    let (slh_dsa, ed448) = filler_halves(1, 3);

    let bytes = HybridSignature::new(slh_dsa.clone(), ed448.clone()).to_bytes();

    assert_eq!(HybridSignature::LEN, SIGNATURE_LEN);
    assert_eq!(bytes.len(), SIGNATURE_LEN);
    assert_eq!(bytes, [slh_dsa.as_bytes(), ed448.as_bytes()].concat());
}

#[test]
fn signature_parses_from_its_bytes() {
    let bytes = filler_signature_bytes(1, 3);
    let (slh_dsa, ed448) = filler_halves(1, 3);

    let signature = HybridSignature::try_from(bytes.as_slice()).unwrap();

    assert_eq!(signature.slh_dsa(), &slh_dsa);
    assert_eq!(signature.ed448(), &ed448);
    assert_eq!(signature.to_bytes(), bytes);
}

/// A plain SLH-DSA signature or a plain Ed448 signature is too short, and so is a signature one
/// byte short.
#[test]
fn signature_of_a_wrong_length_is_rejected() {
    for actual in [
        0,
        SLH_DSA_SIGNATURE_LEN,
        ED448_SIGNATURE_LEN,
        SIGNATURE_LEN - 1,
        SIGNATURE_LEN + 1,
    ] {
        let bytes = vec![1_u8; actual];
        let tagged = TaggedBase64::new(SIGNATURE_TAG, &bytes).unwrap();

        for (form, result) in [
            ("bytes", HybridSignature::try_from(bytes.as_slice())),
            ("tagged", HybridSignature::try_from(&tagged)),
        ] {
            let error = result.unwrap_err();
            assert!(
                matches!(error, Error::SignatureLength { expected: SIGNATURE_LEN, actual: a }
                    if a == actual),
                "{actual} {form}: {error:?}"
            );
        }
    }
}

#[test]
fn signature_tagged_base64_form() {
    let bytes = filler_signature_bytes(1, 3);
    let signature = HybridSignature::try_from(bytes.as_slice()).unwrap();
    let expected = TaggedBase64::new(SIGNATURE_TAG, &bytes).unwrap();

    assert_eq!(TaggedBase64::from(&signature), expected);
    assert_eq!(TaggedBase64::from(signature.clone()), expected);
    assert_eq!(HybridSignature::try_from(&expected).unwrap(), signature);
}

/// The signature's bytes under the tag of a plain SLH-DSA signature, the 0.8 dual signature, a
/// plain Ed448 signature or a hybrid key are no hybrid signature, while under its own tag they
/// are.
#[test]
fn signature_under_another_tag_is_rejected() {
    let bytes = filler_signature_bytes(1, 3);
    let right = TaggedBase64::new(SIGNATURE_TAG, &bytes).unwrap();
    HybridSignature::try_from(&right).unwrap();

    for other in [
        "SLH_DSA_SHA2_128F_SIG",
        "BLS_SLH_DSA_SHA2_128F_ED448_SIG",
        Ed448Signature::TAG,
        PUBLIC_KEY_TAG,
    ] {
        let value = TaggedBase64::new(other, &bytes).unwrap();
        assert_tag_error(HybridSignature::try_from(&value), SIGNATURE_TAG, other);
    }
}

#[test]
fn signature_serde_is_its_tagged_base64() {
    let bytes = filler_signature_bytes(1, 3);
    let signature = HybridSignature::try_from(bytes.as_slice()).unwrap();

    assert_serde_is(
        &signature,
        &TaggedBase64::new(SIGNATURE_TAG, &bytes).unwrap(),
    );
}

#[test]
fn signature_serde_round_trips_a_real_signature() {
    let signature = generated_key().sign(MESSAGE).unwrap();

    assert_serde_is(
        &signature,
        &TaggedBase64::new(SIGNATURE_TAG, &signature.to_bytes()).unwrap(),
    );
}

/// Serde reads the tag: the signature's bytes under a plain signature's tag are no hybrid
/// signature, and a hybrid signature is no plain signature of either half.
#[test]
fn signature_serde_rejects_another_tag() {
    let bytes = filler_signature_bytes(1, 3);
    let signature = HybridSignature::try_from(bytes.as_slice()).unwrap();

    for other in [
        "SLH_DSA_SHA2_128F_SIG",
        "BLS_SLH_DSA_SHA2_128F_ED448_SIG",
        Ed448Signature::TAG,
    ] {
        let value = TaggedBase64::new(other, &bytes).unwrap();
        assert_does_not_deserialize_as::<HybridSignature>(&value);
    }
    let hybrid = TaggedBase64::from(&signature);
    assert_does_not_deserialize_as::<SlhDsaSignature>(&hybrid);
    assert_does_not_deserialize_as::<Ed448Signature>(&hybrid);
    assert_does_not_deserialize_as::<HybridPubKey>(&hybrid);
}

#[test]
fn check_accepts_signers_at_the_threshold_and_returns_their_stake() {
    let table = Table::new();
    let certificate = HybridQc::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

    assert_eq!(certificate.signers(), bits![0, 1, 1, 0]);
    let stake = certificate.check(&table.params(12), MESSAGE).unwrap();
    assert_eq!(stake, U256::from(12));
}

/// The votes arrive in any order. The certificate lists the halves of the signatures in signer
/// order, whatever order they entered the map in.
#[test]
fn assemble_lists_both_halves_in_signer_order() {
    let table = Table::new();
    let ascending = table.sign(&[1, 2, 3]);
    let mut descending = BTreeMap::new();
    for index in [3, 2, 1] {
        descending.insert(index, ascending[&index].clone());
    }
    let in_order = [1, 2, 3].map(|index| &ascending[&index]);

    let certificate = HybridQc::assemble(&table.params(14), &descending).unwrap();

    assert_eq!(certificate.signers(), bits![0, 1, 1, 1]);
    let slh_dsa: Vec<_> = in_order.iter().map(|s| s.slh_dsa().clone()).collect();
    assert_eq!(certificate.slh_dsa().signatures(), slh_dsa);
    let ed448: Vec<_> = in_order.iter().map(|s| s.ed448().clone()).collect();
    assert_eq!(certificate.ed448_signatures(), ed448);
    let stake = certificate.check(&table.params(14), MESSAGE).unwrap();
    assert_eq!(stake, U256::from(14));
}

/// The SLH-DSA halves form an SLH-DSA certificate of `LABEL || message` under the SLH-DSA halves
/// of the keys, and not one of the bare message.
#[test]
fn slh_dsa_part_is_a_certificate_of_the_labelled_message() {
    let table = Table::new();
    let certificate = HybridQc::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();
    let entries = table.slh_dsa_entries();
    let params = CertificateParams {
        entries: &entries,
        threshold: U256::from(12),
    };

    let slh_dsa = certificate.slh_dsa();

    assert_eq!(slh_dsa.signers(), certificate.signers());
    slh_dsa.check(&params, &labelled(MESSAGE)).unwrap();
    let bare = slh_dsa.check(&params, MESSAGE);
    assert!(
        matches!(bare, Err(CertificateError::Signature { entry: 1, .. })),
        "{bare:?}"
    );
}

/// `assemble` takes signatures that do not verify; `check` is what rejects them.
#[test]
fn assemble_does_not_check_the_signatures() {
    let table = Table::new();
    let signatures = BTreeMap::from([(1, filler_signature(1)), (2, filler_signature(2))]);

    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    assert_eq!(certificate.signers(), bits![0, 1, 1, 0]);
    let result = certificate.check(&table.params(12), MESSAGE);
    assert!(
        matches!(
            result,
            Err(HybridQcError::Certificate(CertificateError::Signature {
                entry: 1,
                ..
            }))
        ),
        "{result:?}"
    );
}

#[test]
fn assemble_rejects_a_signer_index_outside_the_stake_table() {
    let table = Table::new();

    for outside in [4, 5, usize::MAX] {
        let signatures = BTreeMap::from([(1, filler_signature(1)), (outside, filler_signature(2))]);

        let result = HybridQc::assemble(&table.params(0), &signatures);
        assert!(
            matches!(
                result,
                Err(HybridQcError::Certificate(CertificateError::SignerIndex {
                    index,
                    entries: 4
                })) if index == outside
            ),
            "{outside}: {result:?}"
        );
    }
}

/// A zero threshold alone would let a certificate of no signatures through.
#[test]
fn assemble_rejects_no_signatures() {
    let table = Table::new();

    let result = HybridQc::assemble(&table.params(0), &BTreeMap::new());
    assert!(
        matches!(
            result,
            Err(HybridQcError::Certificate(CertificateError::NoSigners))
        ),
        "{result:?}"
    );
}

#[test]
fn assemble_rejects_signers_below_the_threshold() {
    let table = Table::new();
    let signatures = BTreeMap::from([(1, filler_signature(1)), (2, filler_signature(2))]);

    let result = HybridQc::assemble(&table.params(13), &signatures);
    assert!(
        matches!(
            &result,
            Err(HybridQcError::Certificate(CertificateError::BelowThreshold { stake, threshold }))
                if *stake == U256::from(12) && *threshold == U256::from(13)
        ),
        "{result:?}"
    );
}

/// A certificate that met one threshold is checked against a higher one.
#[test]
fn check_rejects_stake_below_the_threshold() {
    let table = Table::new();
    let certificate = HybridQc::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

    let result = certificate.check(&table.params(13), MESSAGE);
    assert!(
        matches!(
            &result,
            Err(HybridQcError::Certificate(CertificateError::BelowThreshold { stake, threshold }))
                if *stake == U256::from(12) && *threshold == U256::from(13)
        ),
        "{result:?}"
    );
}

/// A certificate of four signer bits is checked against three entries, and one of three bits
/// against four. The signers hold the threshold in both tables, so the length is what fails.
#[test]
fn check_rejects_signer_bits_of_another_length_than_the_stake_table() {
    let table = Table::new();
    let shorter = HybridQcParams {
        entries: &table.entries[..3],
        threshold: U256::from(12),
    };
    let signatures = table.sign(&[1, 2]);
    let four_bits = HybridQc::assemble(&table.params(12), &signatures).unwrap();
    let three_bits = HybridQc::assemble(&shorter, &signatures).unwrap();
    three_bits.check(&shorter, MESSAGE).unwrap();

    for (case, result, bits, entries) in [
        (
            "4 bits, 3 entries",
            four_bits.check(&shorter, MESSAGE),
            4,
            3,
        ),
        (
            "3 bits, 4 entries",
            three_bits.check(&table.params(12), MESSAGE),
            3,
            4,
        ),
    ] {
        assert!(
            matches!(
                result,
                Err(HybridQcError::Certificate(CertificateError::SignerBits {
                    bits: b,
                    entries: e
                })) if b == bits && e == entries
            ),
            "{case}: {result:?}"
        );
    }
}

/// `assemble` builds no certificate without signers, so this one comes off the wire. One signer
/// meets the zero threshold, so the missing signers are what fails.
#[test]
fn check_rejects_a_certificate_without_signers() {
    let table = Table::new();
    let empty = HybridQc::try_from(pair(CERTIFICATE_TAG, &[], bits![0, 0, 0, 0])).unwrap();

    let result = empty.check(&table.params(0), MESSAGE);
    assert!(
        matches!(
            result,
            Err(HybridQcError::Certificate(CertificateError::NoSigners))
        ),
        "{result:?}"
    );

    let one = HybridQc::assemble(&table.params(0), &table.sign(&[1])).unwrap();
    one.check(&table.params(0), MESSAGE).unwrap();
}

/// Both halves of every signature fail, and the first signer's SLH-DSA half is reported.
#[test]
fn check_rejects_another_message() {
    let table = Table::new();
    let certificate = HybridQc::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

    let result = certificate.check(&table.params(12), b"another message");
    assert_slh_dsa_half_fails(result, 1);
}

/// A signature by a key outside the stake table does not count for the entry it claims.
#[test]
fn check_rejects_a_signature_by_a_key_outside_the_table() {
    let table = Table::new();
    let mut signatures = table.sign(&[1, 2]);
    signatures.insert(2, generated_key().sign(MESSAGE).unwrap());
    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    let result = certificate.check(&table.params(12), MESSAGE);
    assert_slh_dsa_half_fails(result, 2);
}

/// One signer's vote counted twice: its signature under its own index and under another's.
#[test]
fn check_rejects_a_copy_of_a_signature_under_another_signers_index() {
    let table = Table::new();
    let mut signatures = table.sign(&[1]);
    signatures.insert(2, signatures[&1].clone());
    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    let result = certificate.check(&table.params(12), MESSAGE);
    assert_slh_dsa_half_fails(result, 2);
}

/// Every SLH-DSA half is good, so the Ed448 half of entry 2 is what fails.
#[test]
fn check_rejects_a_bad_ed448_half() {
    let table = Table::new();
    let mut signatures = table.sign(&[1, 2]);
    let other = table.keys[2].ed448().sign(&labelled(b"another message"));
    let bad = HybridSignature::new(signatures[&2].slh_dsa().clone(), other.unwrap());
    signatures.insert(2, bad);
    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    let result = certificate.check(&table.params(12), MESSAGE);
    assert_ed448_half_fails(result, 2);
}

/// Each signer's SLH-DSA half with the other's Ed448 half. Every SLH-DSA half is good, so the
/// first signer's Ed448 half is what fails.
#[test]
fn check_rejects_halves_swapped_between_two_signers() {
    let table = Table::new();
    let signed = table.sign(&[1, 2]);
    let mixed = |slh_dsa: usize, ed448: usize| {
        HybridSignature::new(
            signed[&slh_dsa].slh_dsa().clone(),
            signed[&ed448].ed448().clone(),
        )
    };
    let signatures = BTreeMap::from([(1, mixed(1, 2)), (2, mixed(2, 1))]);
    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    let result = certificate.check(&table.params(12), MESSAGE);
    assert_ed448_half_fails(result, 1);
}

/// A verifier pairs the n-th signature with the n-th set bit. `assemble` cannot put them out of
/// order, so the swapped certificate comes off the wire. The same signatures in signer order
/// verify, so the order is what fails.
#[test]
fn check_rejects_signatures_out_of_signer_order() {
    let table = Table::new();
    let signatures = table.sign(&[1, 2]);
    let swapped = [signatures[&2].to_bytes(), signatures[&1].to_bytes()].concat();
    let certificate =
        HybridQc::try_from(pair(CERTIFICATE_TAG, &swapped, bits![0, 1, 1, 0])).unwrap();

    let result = certificate.check(&table.params(12), MESSAGE);
    assert_slh_dsa_half_fails(result, 1);

    let in_order = HybridQc::assemble(&table.params(12), &signatures).unwrap();
    in_order.check(&table.params(12), MESSAGE).unwrap();
}

/// Plain signatures of the bare message by both halves of each signer's key are no certificate:
/// the label is required.
#[test]
fn check_rejects_plain_signatures_of_the_bare_message() {
    let table = Table::new();
    let plain = |entry: usize| {
        let key = &table.keys[entry];
        HybridSignature::new(
            key.slh_dsa().sign(MESSAGE).unwrap(),
            key.ed448().sign(MESSAGE).unwrap(),
        )
    };
    let signatures = BTreeMap::from([(1, plain(1)), (2, plain(2))]);
    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    let result = certificate.check(&table.params(12), MESSAGE);
    assert_slh_dsa_half_fails(result, 1);
}

/// Each signature in the value is its SLH-DSA half, then its Ed448 half. The halves hold
/// different fillers here, so a mix-up shows.
#[test]
fn certificate_value_holds_each_signature_as_its_slh_dsa_then_its_ed448_half() {
    let value = [filler_signature_bytes(1, 3), filler_signature_bytes(2, 4)].concat();

    let certificate = HybridQc::try_from(pair(CERTIFICATE_TAG, &value, bits![0, 1, 1, 0])).unwrap();

    let (first, third) = filler_halves(1, 3);
    let (second, fourth) = filler_halves(2, 4);
    assert_eq!(certificate.signers(), bits![0, 1, 1, 0]);
    assert_eq!(certificate.slh_dsa().signers(), bits![0, 1, 1, 0]);
    assert_eq!(certificate.slh_dsa().signatures(), [first, second]);
    assert_eq!(certificate.ed448_signatures(), [third, fourth]);
}

/// The first element is the hybrid signatures joined end to end in signer order, under the
/// certificate's tag; the second is the signer bits.
#[test]
fn certificate_encodes_as_its_signatures_under_its_tag_and_its_signer_bits() {
    let table = Table::new();
    let signatures = table.sign(&[1, 2]);
    let certificate = HybridQc::assemble(&table.params(12), &signatures).unwrap();

    let (tagged, signers) = <(TaggedBase64, BitVec)>::from(&certificate);

    assert_eq!(tagged.tag(), CERTIFICATE_TAG);
    let joined = [signatures[&1].to_bytes(), signatures[&2].to_bytes()].concat();
    assert_eq!(tagged.value(), joined);
    assert_eq!(signers, bits![0, 1, 1, 0]);
    assert_eq!(HybridQc::try_from((tagged, signers)).unwrap(), certificate);
}

/// Serde writes exactly the pair, in bincode and in JSON, which is the shape of the other
/// certificates: a reader tells the schemes apart by the tag.
#[test]
fn certificate_serializes_as_the_pair() {
    let pair = pair(CERTIFICATE_TAG, &filler_bytes(&[1, 2]), bits![0, 1, 1, 0]);

    let certificate = HybridQc::try_from(pair.clone()).unwrap();

    assert_eq!(<(TaggedBase64, BitVec)>::from(&certificate), pair);
    assert_eq!(
        bincode::serialize(&certificate).unwrap(),
        bincode::serialize(&pair).unwrap()
    );
    assert_eq!(
        bincode_opts().serialize(&certificate).unwrap(),
        bincode_opts().serialize(&pair).unwrap()
    );
    assert_eq!(
        serde_json::to_string(&certificate).unwrap(),
        serde_json::to_string(&pair).unwrap()
    );
}

#[test]
fn certificate_serde_round_trips() {
    let table = Table::new();
    let certificate = HybridQc::assemble(&table.params(12), &table.sign(&[1, 2])).unwrap();

    let bytes = bincode::serialize(&certificate).unwrap();
    let decoded: HybridQc = bincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, certificate);
    decoded.check(&table.params(12), MESSAGE).unwrap();

    let bytes = bincode_opts().serialize(&certificate).unwrap();
    let decoded: HybridQc = bincode_opts().deserialize(&bytes).unwrap();
    assert_eq!(decoded, certificate);

    let json = serde_json::to_string(&certificate).unwrap();
    assert_eq!(
        serde_json::from_str::<HybridQc>(&json).unwrap(),
        certificate
    );
}

/// The value under the tag of a plain SLH-DSA certificate, a dual certificate or a hybrid
/// signature is no hybrid certificate, while under its own tag it is.
#[test]
fn certificate_under_another_tag_is_rejected() {
    let value = filler_bytes(&[1, 2]);
    HybridQc::try_from(pair(CERTIFICATE_TAG, &value, bits![0, 1, 1, 0])).unwrap();

    for other in [
        SLH_DSA_CERTIFICATE_TAG,
        "BLS_SLH_DSA_SHA2_128F_ED448_QC",
        SIGNATURE_TAG,
    ] {
        let pair = pair(other, &value, bits![0, 1, 1, 0]);
        let bytes = bincode::serialize(&pair).unwrap();
        assert!(bincode::deserialize::<HybridQc>(&bytes).is_err(), "{other}");

        let error = HybridQc::try_from(pair).unwrap_err();
        assert!(
            matches!(
                &error,
                HybridQcError::Tag(Error::Tag { expected, actual })
                    if *expected == CERTIFICATE_TAG && actual == other
            ),
            "{other}: {error:?}"
        );
    }
}

/// A reader of one certificate fails on the other by its tag, and does not misread it.
#[test]
fn slh_dsa_and_hybrid_certificates_do_not_decode_as_each_other() {
    let slh_dsa_value: Vec<u8> = [1, 2]
        .iter()
        .flat_map(|&fill| vec![fill; SLH_DSA_SIGNATURE_LEN])
        .collect();
    let slh_dsa = SlhDsaQc::try_from(pair(
        SLH_DSA_CERTIFICATE_TAG,
        &slh_dsa_value,
        bits![0, 1, 1, 0],
    ))
    .unwrap();
    let hybrid = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);

    let bytes = bincode::serialize(&slh_dsa).unwrap();
    assert!(bincode::deserialize::<HybridQc>(&bytes).is_err());
    let json = serde_json::to_string(&slh_dsa).unwrap();
    assert!(serde_json::from_str::<HybridQc>(&json).is_err());

    let bytes = bincode::serialize(&hybrid).unwrap();
    assert!(bincode::deserialize::<SlhDsaQc>(&bytes).is_err());
    let json = serde_json::to_string(&hybrid).unwrap();
    assert!(serde_json::from_str::<SlhDsaQc>(&json).is_err());
    let error = SlhDsaQc::try_from(<(TaggedBase64, BitVec)>::from(&hybrid)).unwrap_err();
    assert!(
        matches!(
            &error,
            CertificateError::Tag(hotshot_types::slh_dsa::Error::Tag { expected, actual })
                if *expected == SLH_DSA_CERTIFICATE_TAG && actual == CERTIFICATE_TAG
        ),
        "{error:?}"
    );
}

/// One byte short or over, one byte, and two plain SLH-DSA signatures are no whole number of
/// hybrid signatures.
#[test]
fn certificate_with_a_partial_signature_is_rejected() {
    let whole = filler_bytes(&[1, 2]);

    for len in [
        whole.len() - 1,
        whole.len() + 1,
        1,
        SLH_DSA_SIGNATURE_LEN,
        2 * SLH_DSA_SIGNATURE_LEN,
    ] {
        let bytes: Vec<u8> = whole.iter().copied().cycle().take(len).collect();

        let error =
            HybridQc::try_from(pair(CERTIFICATE_TAG, &bytes, bits![0, 1, 1, 0])).unwrap_err();
        assert!(
            matches!(error, HybridQcError::SignaturesLength { bytes, signature_len: SIGNATURE_LEN }
                if bytes == len),
            "length {len}: {error:?}"
        );
    }
}

/// A certificate off the wire has one signature for each signer, as an assembled one has. The
/// same encoding with the right count decodes, so the count is what fails.
#[test]
fn certificate_with_a_signature_count_other_than_its_signers_is_rejected() {
    for fills in [&[][..], &[1], &[1, 2, 3]] {
        let pair = pair(CERTIFICATE_TAG, &filler_bytes(fills), bits![0, 1, 1, 0]);
        let bytes = bincode::serialize(&pair).unwrap();
        assert!(bincode::deserialize::<HybridQc>(&bytes).is_err());

        let error = HybridQc::try_from(pair).unwrap_err();
        assert!(
            matches!(
                error,
                HybridQcError::Certificate(CertificateError::SignatureCount {
                    signatures,
                    signers: 2
                }) if signatures == fills.len()
            ),
            "{} signatures: {error:?}",
            fills.len()
        );
    }

    let pair = pair(CERTIFICATE_TAG, &filler_bytes(&[1, 2]), bits![0, 1, 1, 0]);
    HybridQc::try_from(pair).unwrap();
}

/// The commitment bytes are a consensus rule, so they are pinned for a fixed certificate.
#[test]
fn commitment_bytes_are_pinned() {
    let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);
    let signers = bincode_opts().serialize(bits![0, 1, 1, 0]).unwrap();
    let slh_dsa = [
        vec![1_u8; SLH_DSA_SIGNATURE_LEN],
        vec![2; SLH_DSA_SIGNATURE_LEN],
    ];
    let ed448 = [
        vec![1_u8; ED448_SIGNATURE_LEN],
        vec![2; ED448_SIGNATURE_LEN],
    ];
    let digest = Sha256::new()
        .chain_update(Sha256::digest(slh_dsa.concat()))
        .chain_update(ed448.concat())
        .finalize();
    let expected = [
        b"Yes".as_slice(),
        b"bitvec proof",
        &signers,
        b"slh-dsa ed448 signatures digest",
        &digest,
    ]
    .concat();

    let bytes = certificate.commitment_bytes();

    assert_eq!(bytes, expected);
    assert_eq!(bytes.len(), 131);
    // The same bytes from outside this crate: the signer bits as bincode lays them out (the
    // pinned bytes of `slh_dsa::certificate`'s `commitment_bytes_are_pinned`), the label as
    // ASCII, and the digest from Python's `hashlib.sha256`, checked with `sha256sum`:
    // SHA-256(SHA-256(17088 bytes 0x01, 17088 bytes 0x02) || 114 bytes 0x01, 114 bytes 0x02).
    assert_eq!(
        hex::encode(&bytes),
        concat!(
            "596573",
            "6269747665632070726f6f66",
            "1300000000000000",
            "6269747665633a3a6f726465723a3a4c736230",
            "4000",
            "0400000000000000",
            "0100000000000000",
            "0600000000000000",
            "736c682d647361206564343438207369676e61747572657320646967657374",
            "e7d64e98b597caf477e2d4b765330de0e7a4ff50a1e1caaa48a674b485816fc7",
        )
    );
}

/// One byte changed in either half of either signature, the signatures in the other order, or
/// other signer bits each give other commitment bytes.
#[test]
fn commitment_bytes_cover_both_halves_the_order_and_the_signers() {
    let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);
    let bytes = certificate.commitment_bytes();
    assert_eq!(bytes, certificate.clone().commitment_bytes());

    for (byte, index) in [
        ("the first SLH-DSA half's first", 0),
        ("the first SLH-DSA half's last", SLH_DSA_SIGNATURE_LEN - 1),
        ("the first Ed448 half's first", SLH_DSA_SIGNATURE_LEN),
        ("the first Ed448 half's last", SIGNATURE_LEN - 1),
        ("the second SLH-DSA half's first", SIGNATURE_LEN),
        ("the second Ed448 half's last", 2 * SIGNATURE_LEN - 1),
    ] {
        let mut value = filler_bytes(&[1, 2]);
        value[index] ^= 0x01;
        let changed = HybridQc::try_from(pair(CERTIFICATE_TAG, &value, bits![0, 1, 1, 0]));
        assert_ne!(changed.unwrap().commitment_bytes(), bytes, "{byte} byte");
    }

    let swapped = filler_certificate(bits![0, 1, 1, 0], &[2, 1]);
    assert_ne!(swapped.commitment_bytes(), bytes, "swapped");

    for signers in [bits![1, 0, 1, 0], bits![0, 1, 1, 0, 0]] {
        let other_signers = filler_certificate(signers, &[1, 2]);
        assert_ne!(other_signers.commitment_bytes(), bytes, "{signers}");
    }
}

/// The hybrid certificate never commits to the bytes its SLH-DSA part alone commits to.
#[test]
fn commitment_bytes_differ_from_those_of_the_slh_dsa_part() {
    let certificate = filler_certificate(bits![0, 1, 1, 0], &[1, 2]);

    assert_ne!(
        certificate.commitment_bytes(),
        certificate.slh_dsa().commitment_bytes()
    );
}

/// Every commitment copies and hashes these bytes, so only the signer bits make them grow: the
/// label, the prefix and one digest, whatever the number of signatures.
#[test]
fn commitment_bytes_grow_only_with_the_signer_bits() {
    for (signers, fills) in [
        (bits![0, 1, 0, 0], &[1][..]),
        (bits![0, 1, 1, 0], &[1, 2][..]),
        (bits![1, 1, 1, 0], &[1, 2, 3][..]),
    ] {
        let certificate = filler_certificate(signers, fills);
        let encoding = bincode_opts().serialize(signers).unwrap();

        let len = certificate.commitment_bytes().len();
        assert_eq!(len, 3 + 12 + encoding.len() + 31 + 32, "{signers}");
    }
}

/// The light client takes a key as three fields, as it takes a BLS key: a digest of both halves
/// and two zeros.
#[test]
fn light_client_fields_are_a_digest_of_both_halves_and_two_zeros() {
    let bytes = fixed_key_bytes();
    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();
    let digest = Sha256::new()
        .chain_update(b"SLH-DSA and Ed448 light client key")
        .chain_update(b"SLH-DSA-SHA2-128f")
        .chain_update(&bytes)
        .finalize();
    // From Python's `hashlib.sha256` over the same bytes, checked with `sha256sum`.
    assert_eq!(
        hex::encode(digest),
        "42ad1bdb204ac817155076e986f90384992044b5ba887f23700abe48dba9feeb"
    );
    let zero = CircuitField::from(0_u64);

    let fields = key.to_fields();

    assert_eq!(<HybridPubKey as ToFieldsLightClientCompat>::SIZE, 3);
    assert_eq!(
        fields,
        [
            CircuitField::from_le_bytes_mod_order(&digest[..31]),
            zero,
            zero
        ]
    );
    // The first 31 bytes of the digest as a little-endian integer, from Python's
    // `int.from_bytes(digest[:31], "little")`. It is below the field's modulus.
    let first = "449951461475300570879473596224867406028129165532120349518804505102368091458";
    assert_eq!(fields[0], CircuitField::from_str(first).unwrap());
}

/// The fields are not those of the SLH-DSA half alone, and change with the Ed448 half.
#[test]
fn light_client_fields_cover_the_ed448_half() {
    let bytes = fixed_key_bytes();
    let key = HybridPubKey::try_from(bytes.as_slice()).unwrap();
    let mut other = bytes.clone();
    *other.last_mut().unwrap() ^= 0x01;
    let other_ed448 = HybridPubKey::try_from(other.as_slice()).unwrap();
    assert_eq!(other_ed448.slh_dsa(), key.slh_dsa());

    assert_ne!(key.to_fields(), key.slh_dsa().to_fields());
    assert_ne!(other_ed448.to_fields(), key.to_fields());
}

/// Checks that `result` is the error of entry `entry`'s SLH-DSA half.
fn assert_slh_dsa_half_fails(result: Result<U256, HybridQcError>, entry: usize) {
    assert!(
        matches!(
            result,
            Err(HybridQcError::Certificate(CertificateError::Signature { entry: e, .. }))
                if e == entry
        ),
        "{result:?}"
    );
}

/// Checks that `result` is the error of entry `entry`'s Ed448 half.
fn assert_ed448_half_fails(result: Result<U256, HybridQcError>, entry: usize) {
    assert!(
        matches!(result, Err(HybridQcError::Ed448Signature { entry: e, .. }) if e == entry),
        "{result:?}"
    );
}

/// Checks that `result` is the error of a value under the tag `actual` where `expected` belongs.
fn assert_tag_error<T: Debug>(result: Result<T, Error>, expected: &str, actual: &str) {
    let error = result.unwrap_err();
    assert!(
        matches!(&error, Error::Tag { expected: e, actual: a } if *e == expected && a == actual),
        "{actual}: {error:?}"
    );
}

/// Checks that `value` serializes as `expected` does, in JSON and in both bincode forms, and back.
fn assert_serde_is<T>(value: &T, expected: &TaggedBase64)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let json = serde_json::to_string(value).unwrap();
    assert_eq!(json, serde_json::to_string(expected).unwrap());
    assert_eq!(json, format!("\"{expected}\""));
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value);

    let bytes = bincode::serialize(value).unwrap();
    assert_eq!(bytes, bincode::serialize(expected).unwrap());
    assert_eq!(&bincode::deserialize::<T>(&bytes).unwrap(), value);

    let bytes = bincode_opts().serialize(value).unwrap();
    assert_eq!(bytes, bincode_opts().serialize(expected).unwrap());
    assert_eq!(&bincode_opts().deserialize::<T>(&bytes).unwrap(), value);
}

/// Checks that `T` does not deserialize from `value`, in JSON or in either bincode form.
fn assert_does_not_deserialize_as<T: DeserializeOwned + Debug>(value: &TaggedBase64) {
    let json = serde_json::to_string(value).unwrap();
    let result = serde_json::from_str::<T>(&json);
    assert!(result.is_err(), "{}: {result:?}", value.tag());

    let bytes = bincode::serialize(value).unwrap();
    let result = bincode::deserialize::<T>(&bytes);
    assert!(result.is_err(), "{}: {result:?}", value.tag());

    let bytes = bincode_opts().serialize(value).unwrap();
    let result = bincode_opts().deserialize::<T>(&bytes);
    assert!(result.is_err(), "{}: {result:?}", value.tag());
}

/// `LABEL || message`, the bytes each half signs.
fn labelled(message: &[u8]) -> Vec<u8> {
    [LABEL_BYTES, message].concat()
}

/// A key of two freshly generated halves.
fn generated_key() -> HybridPrivKey {
    HybridPrivKey::new(
        SlhDsaPrivKey::generate().unwrap(),
        Ed448PrivKey::generate().unwrap(),
    )
}

/// The bytes 0, 1, ..., 88: an SLH-DSA key of 0 to 31, then an Ed448 key of 32 to 88.
fn fixed_key_bytes() -> Vec<u8> {
    (0..PUBLIC_KEY_LEN as u8).collect()
}

/// The halves of [`fixed_key_bytes`].
fn fixed_halves() -> (SlhDsaPubKey, Ed448PubKey) {
    let bytes = fixed_key_bytes();
    let (slh_dsa, ed448) = bytes.split_at(SLH_DSA_KEY_LEN);
    (
        SlhDsaPubKey::try_from(slh_dsa).unwrap(),
        Ed448PubKey::try_from(ed448).unwrap(),
    )
}

/// An SLH-DSA signature of the bytes `slh_dsa` and an Ed448 signature of the bytes `ed448`.
/// Nothing but verifying looks into a signature.
fn filler_halves(slh_dsa: u8, ed448: u8) -> (SlhDsaSignature, Ed448Signature) {
    (
        SlhDsaSignature::try_from(vec![slh_dsa; SLH_DSA_SIGNATURE_LEN]).unwrap(),
        Ed448Signature::try_from([ed448; ED448_SIGNATURE_LEN].as_slice()).unwrap(),
    )
}

/// The bytes of a hybrid signature of the halves of [`filler_halves`].
fn filler_signature_bytes(slh_dsa: u8, ed448: u8) -> Vec<u8> {
    [
        vec![slh_dsa; SLH_DSA_SIGNATURE_LEN],
        vec![ed448; ED448_SIGNATURE_LEN],
    ]
    .concat()
}

/// A hybrid signature whose bytes are all `fill`.
fn filler_signature(fill: u8) -> HybridSignature {
    HybridSignature::try_from(filler_signature_bytes(fill, fill).as_slice()).unwrap()
}

/// Hybrid signatures whose bytes are all `fill`, one for each of `fills`, joined end to end.
fn filler_bytes(fills: &[u8]) -> Vec<u8> {
    fills
        .iter()
        .flat_map(|&fill| filler_signature_bytes(fill, fill))
        .collect()
}

/// The certificate of `signers` with the signatures of [`filler_bytes`].
fn filler_certificate(signers: &BitSlice, fills: &[u8]) -> HybridQc {
    HybridQc::try_from(pair(CERTIFICATE_TAG, &filler_bytes(fills), signers)).unwrap()
}

/// The encoding of a certificate, built by hand.
fn pair(tag: &str, signatures: &[u8], signers: &BitSlice) -> (TaggedBase64, BitVec) {
    (TaggedBase64::new(tag, signatures).unwrap(), signers.into())
}

/// A stake table of four members, with their secret keys.
struct Table {
    keys: Vec<HybridPrivKey>,
    entries: Vec<StakeTableEntry<HybridPubKey>>,
}

impl Table {
    fn new() -> Self {
        let keys: Vec<_> = STAKES.iter().map(|_| generated_key()).collect();
        let entries = keys
            .iter()
            .zip(STAKES)
            .map(|(key, stake)| StakeTableEntry {
                stake_key: key.public_key(),
                stake_amount: U256::from(stake),
            })
            .collect();
        Self { keys, entries }
    }

    fn params(&self, threshold: u8) -> HybridQcParams<'_> {
        HybridQcParams {
            entries: &self.entries,
            threshold: U256::from(threshold),
        }
    }

    /// The same stake table with the SLH-DSA halves of the keys.
    fn slh_dsa_entries(&self) -> Vec<StakeTableEntry<SlhDsaPubKey>> {
        self.entries
            .iter()
            .map(|entry| StakeTableEntry {
                stake_key: entry.stake_key.slh_dsa(),
                stake_amount: entry.stake_amount,
            })
            .collect()
    }

    /// Signatures of `MESSAGE` by the members at `entries`, each under its member's index.
    fn sign(&self, entries: &[usize]) -> BTreeMap<usize, HybridSignature> {
        entries
            .iter()
            .map(|&entry| (entry, self.keys[entry].sign(MESSAGE).unwrap()))
            .collect()
    }
}

/// The values of one parameter set that name it.
struct Set {
    /// The name in FIPS 205.
    name: &'static str,
    /// The part of the set's tags that names it, as in `SLH_DSA_<name>_SIG`.
    tag_name: &'static str,
    label: &'static [u8],
    hybrid_tags: [&'static str; 3],
    /// The set's tags from before the hybrid scheme.
    tags: [&'static str; 6],
}

fn set<P: ParameterSet>() -> Set {
    let tag_name = P::SIGNATURE_TAG
        .strip_prefix("SLH_DSA_")
        .and_then(|tag| tag.strip_suffix("_SIG"))
        .unwrap();
    Set {
        name: P::NAME.to_str().unwrap(),
        tag_name,
        label: P::HYBRID_LABEL,
        hybrid_tags: [
            P::HYBRID_PUBLIC_KEY_TAG,
            P::HYBRID_SIGNATURE_TAG,
            P::HYBRID_CERTIFICATE_TAG,
        ],
        tags: [
            P::PUBLIC_KEY_TAG,
            P::SECRET_KEY_TAG,
            P::SIGNATURE_TAG,
            P::CERTIFICATE_TAG,
            P::DUAL_SIGNATURE_TAG,
            P::DUAL_CERTIFICATE_TAG,
        ],
    }
}

/// The twelve parameter sets of FIPS 205.
fn sets() -> [Set; 12] {
    [
        set::<Sha2_128s>(),
        set::<Sha2_128f>(),
        set::<Sha2_192s>(),
        set::<Sha2_192f>(),
        set::<Sha2_256s>(),
        set::<Sha2_256f>(),
        set::<Shake128s>(),
        set::<Shake128f>(),
        set::<Shake192s>(),
        set::<Shake192f>(),
        set::<Shake256s>(),
        set::<Shake256f>(),
    ]
}
