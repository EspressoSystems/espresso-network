//! The dual forms of the consensus signature and certificate: a BLS and a hybrid (SLH-DSA and
//! Ed448) signature over the same data, as a vote for an upgrade to the signing version carries
//! them, and the certificate of such votes.
//!
//! A dual value encodes under its own tags, so a binary of the 0.7 release, which reads a bare
//! BLS signature and a bare BLS pair, rejects it.

use std::{collections::BTreeMap, fmt::Debug};

use alloy_primitives::U256;
use bincode::Options;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_signature::{
        ConsensusDecodeError, ConsensusPrivKey, ConsensusQc, ConsensusSignature,
    },
    data::{EpochNumber, ViewNumber},
    ed448::Ed448PrivKey,
    hybrid::{HybridQc, HybridQcParams, HybridSignature},
    signature_key::{BLSPubKey, BLSSignature},
    simple_vote::UpgradeProposalData2,
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey},
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;
use versions::{SLH_DSA_VERSION, Version, version};

type Sig = ConsensusSignature;
type Qc = ConsensusQc;

/// 32 bytes, the length of the vote commitment a BLS certificate signs.
const MESSAGE: &[u8; 32] = b"dual signature encoding message!";
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;
const DUAL_SIGNATURE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_ED448_SIG";
const DUAL_CERTIFICATE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_ED448_QC";

/// The value is the bytes under the bare BLS signature's own tag, then the hybrid signature: its
/// SLH-DSA half, then its Ed448 half.
#[test]
fn dual_signature_tagged_base64_is_the_bls_bytes_then_the_slh_dsa_bytes() {
    let (bls, hybrid) = signature_halves(&validator(0));
    let value = Sig::Dual(bls.clone(), hybrid.clone());

    let tagged = TaggedBase64::from(&value);
    assert_eq!(tagged.tag(), DUAL_SIGNATURE_TAG);
    assert_eq!(tagged.tag(), ConsensusParameterSet::DUAL_SIGNATURE_TAG);
    assert_eq!(tagged.value(), dual_signature_bytes(&bls, &hybrid));
    assert_eq!(TaggedBase64::from(value.clone()), tagged);
    assert_eq!(Sig::try_from(&tagged).unwrap(), value);
}

#[test]
fn dual_signature_encodes_as_its_tagged_base64() {
    let (bls, hybrid) = signature_halves(&validator(0));
    let expected =
        TaggedBase64::new(DUAL_SIGNATURE_TAG, &dual_signature_bytes(&bls, &hybrid)).unwrap();

    assert_encodes_like(&Sig::Dual(bls, hybrid), &expected);
}

#[test]
fn dual_signature_round_trips() {
    let (bls, hybrid) = signature_halves(&validator(0));

    assert_round_trips(&Sig::Dual(bls, hybrid));
}

/// The value without its last byte is malformed, while the whole value decodes.
#[test]
fn dual_signature_one_byte_short_is_rejected() {
    let (bls, hybrid) = signature_halves(&validator(0));
    let bytes = dual_signature_bytes(&bls, &hybrid);
    let whole = TaggedBase64::new(DUAL_SIGNATURE_TAG, &bytes).unwrap();
    assert_eq!(Sig::try_from(&whole).unwrap(), Sig::Dual(bls, hybrid));

    let tagged = TaggedBase64::new(DUAL_SIGNATURE_TAG, &bytes[..bytes.len() - 1]).unwrap();
    assert_malformed_dual_signature(&tagged);
}

/// A byte between the BLS and the hybrid half is malformed: a BLS signature decodes from the
/// front of its bytes, so the BLS half must be exactly the BLS signature's bytes.
#[test]
fn dual_signature_with_a_byte_between_its_halves_is_rejected() {
    let (bls, hybrid) = signature_halves(&validator(0));
    let bls_bytes = TaggedBase64::from(&bls).value();
    let tagged = TaggedBase64::new(
        DUAL_SIGNATURE_TAG,
        &[bls_bytes.as_slice(), &[0], &hybrid_bytes(&hybrid)].concat(),
    )
    .unwrap();
    assert_malformed_dual_signature(&tagged);
}

/// Bytes of the BLS signature's length that are no compressed curve point, then a valid hybrid
/// signature, are malformed, while the valid BLS bytes before the same hybrid signature decode.
#[test]
fn dual_signature_with_an_invalid_bls_part_is_rejected() {
    let (bls, hybrid) = signature_halves(&validator(0));
    let whole =
        TaggedBase64::new(DUAL_SIGNATURE_TAG, &dual_signature_bytes(&bls, &hybrid)).unwrap();
    assert_eq!(
        Sig::try_from(&whole).unwrap(),
        Sig::Dual(bls.clone(), hybrid.clone())
    );
    let not_a_point = vec![0xff; TaggedBase64::from(&bls).value().len()];
    let bare = TaggedBase64::new("BLS_SIG", &not_a_point).unwrap();
    assert!(
        BLSSignature::try_from(&bare).is_err(),
        "the bytes are a BLS signature"
    );

    let tagged = TaggedBase64::new(
        DUAL_SIGNATURE_TAG,
        &[not_a_point.as_slice(), &hybrid_bytes(&hybrid)].concat(),
    )
    .unwrap();
    assert_malformed_dual_signature(&tagged);
}

/// The first element holds the BLS aggregate's bytes and then the hybrid signatures, each its
/// SLH-DSA half and then its Ed448 half; the second is the signer bits.
#[test]
fn dual_certificate_encodes_as_the_pair_of_its_tagged_base64_and_signer_bits() {
    let (aggregate, certificate) = certificate_halves(&validators());
    let expected = (
        TaggedBase64::new(
            DUAL_CERTIFICATE_TAG,
            &dual_certificate_bytes(&aggregate, &certificate),
        )
        .unwrap(),
        certificate.signers().to_bitvec(),
    );

    assert_eq!(
        ConsensusParameterSet::DUAL_CERTIFICATE_TAG,
        DUAL_CERTIFICATE_TAG
    );
    assert_encodes_like(&Qc::Dual(aggregate, certificate), &expected);
}

#[test]
fn dual_certificate_round_trips() {
    let (aggregate, certificate) = certificate_halves(&validators());

    assert_round_trips(&Qc::Dual(aggregate, certificate));
}

/// One hybrid signature short, or one too many, for the set bits is malformed, while one for
/// each set bit decodes.
#[test]
fn dual_certificate_with_a_signature_count_other_than_its_signers_is_rejected() {
    let (aggregate, certificate) = certificate_halves(&validators());
    let signatures = hybrid_signatures(&certificate);
    assert_eq!(signatures.len(), SIGNERS.len());
    let pair_of = |signatures: &[&HybridSignature]| {
        let mut bytes = TaggedBase64::from(&aggregate).value();
        for signature in signatures {
            bytes.extend_from_slice(&hybrid_bytes(signature));
        }
        (
            TaggedBase64::new(DUAL_CERTIFICATE_TAG, &bytes).unwrap(),
            certificate.signers().to_bitvec(),
        )
    };
    let whole = pair_of(&[&signatures[0], &signatures[1]]);
    let json = serde_json::to_string(&whole).unwrap();
    assert_eq!(
        serde_json::from_str::<Qc>(&json).unwrap(),
        Qc::Dual(aggregate.clone(), certificate.clone())
    );

    for (label, pair) in [
        ("one short", pair_of(&[&signatures[0]])),
        (
            "one too many",
            pair_of(&[&signatures[0], &signatures[1], &signatures[1]]),
        ),
    ] {
        assert_does_not_decode_as::<Qc, _>(&pair);
        let json = serde_json::to_string(&pair).unwrap();
        let error = serde_json::from_str::<Qc>(&json).unwrap_err();
        let malformed = format!("malformed {DUAL_CERTIFICATE_TAG} value");
        assert!(error.to_string().contains(&malformed), "{label}: {error}");
    }
}

#[test]
fn dual_certificate_signer_bits_are_the_shared_bits() {
    let (aggregate, certificate) = certificate_halves(&validators());
    let qc = Qc::Dual(aggregate, certificate.clone());

    assert_eq!(qc.signer_bits(), certificate.signers());
    assert_eq!(qc.signer_bits(), bits_of(&SIGNERS).as_bitslice());
}

/// The bytes of the BLS certificate of the same aggregate and bits, then the label and digest of
/// the hybrid signatures: SHA-256 of the SLH-DSA signatures' digest, then the Ed448 signatures.
/// They differ from both single-scheme certificates' bytes, and from the bare SLH-DSA
/// certificate's.
#[test]
fn dual_certificate_commitment_bytes_are_the_bls_bytes_then_the_slh_dsa_digest() {
    let validators = validators();
    let (aggregate, certificate) = certificate_halves(&validators);
    let bls = Qc::Bls(aggregate.clone(), certificate.signers().to_bitvec());
    let hybrid = hybrid_certificate(&validators);
    assert_eq!(hybrid.signers(), certificate.signers());
    let slh_dsa = Qc::SlhDsa(hybrid);
    let bare_slh_dsa = certificate.slh_dsa().commitment_bytes();
    let mut slh_dsa_digest = Sha256::new();
    for signature in certificate.slh_dsa().signatures() {
        slh_dsa_digest.update(signature.as_bytes());
    }
    let mut digest = Sha256::new();
    digest.update(slh_dsa_digest.finalize());
    for signature in certificate.ed448_signatures() {
        digest.update(signature.as_bytes());
    }
    let mut expected = bls.commitment_bytes();
    expected.extend(b"slh-dsa ed448 signatures digest");
    expected.extend(digest.finalize());

    let bytes = Qc::Dual(aggregate, certificate).commitment_bytes();
    assert_eq!(bytes, expected);
    assert_ne!(bytes, bls.commitment_bytes());
    assert_ne!(bytes, slh_dsa.commitment_bytes());
    assert_ne!(bytes, bare_slh_dsa);
}

/// A binary of the 0.7 release reads a vote's signature as a bare BLS signature. It must fail,
/// and not misread it.
#[test]
fn dual_signature_does_not_decode_as_a_bare_bls_signature() {
    let (bls, hybrid) = signature_halves(&validator(0));

    assert_does_not_decode_as::<BLSSignature, _>(&Sig::Dual(bls, hybrid));
}

#[test]
fn dual_certificate_does_not_decode_as_a_bare_bls_pair() {
    let (aggregate, certificate) = certificate_halves(&validators());

    assert_does_not_decode_as::<(BLSSignature, BitVec), _>(&Qc::Dual(aggregate, certificate));
}

#[test]
fn upgrade_crosses_the_signing_version_only_from_below_it_to_at_or_above_it() {
    assert_eq!(SLH_DSA_VERSION, version(0, 8));
    for (old_version, new_version, crosses) in [
        (version(0, 7), version(0, 8), true),
        (version(0, 5), version(0, 8), true),
        (version(0, 7), version(0, 9), true),
        (version(0, 6), version(0, 7), false),
        (version(0, 8), version(0, 9), false),
        (version(0, 7), version(0, 7), false),
    ] {
        assert_eq!(
            upgrade_data(old_version, new_version).crosses_signing_version(),
            crosses,
            "{old_version} -> {new_version}"
        );
    }
}

/// Checks that `value` encodes to the bytes `expected` encodes to, in every wire encoding.
fn assert_encodes_like<T: Serialize, E: Serialize>(value: &T, expected: &E) {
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

/// Checks that `tagged`, under the dual signature's tag, decodes as no signature: a malformed
/// value of that tag, and no value in any wire encoding.
fn assert_malformed_dual_signature(tagged: &TaggedBase64) {
    let result = Sig::try_from(tagged);
    assert!(
        matches!(&result, Err(ConsensusDecodeError::Malformed { tag, .. }) if tag == DUAL_SIGNATURE_TAG),
        "{result:?}"
    );
    assert_does_not_decode_as::<Sig, _>(tagged);
}

/// Checks that `value` decodes as itself, in every wire encoding.
fn assert_round_trips<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let bytes = bincode::serialize(value).unwrap();
    assert_eq!(
        &bincode::deserialize::<T>(&bytes).unwrap(),
        value,
        "bincode"
    );
    let bytes = bincode_opts().serialize(value).unwrap();
    assert_eq!(
        &bincode_opts().deserialize::<T>(&bytes).unwrap(),
        value,
        "bincode_opts"
    );
    let json = serde_json::to_string(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value, "JSON");
}

/// Checks that what `encoded` encodes to does not decode as `T`, in any wire encoding.
fn assert_does_not_decode_as<T, E>(encoded: &E)
where
    T: DeserializeOwned + Debug,
    E: Serialize,
{
    let bytes = bincode::serialize(encoded).unwrap();
    let result = bincode::deserialize::<T>(&bytes);
    assert!(result.is_err(), "bincode: {result:?}");
    let bytes = bincode_opts().serialize(encoded).unwrap();
    let result = bincode_opts().deserialize::<T>(&bytes);
    assert!(result.is_err(), "bincode_opts: {result:?}");
    let json = serde_json::to_string(encoded).unwrap();
    let result = serde_json::from_str::<T>(&json);
    assert!(result.is_err(), "JSON: {result:?}");
}

/// The bytes under the bare BLS signature's tag, then the hybrid signature's bytes.
fn dual_signature_bytes(bls: &BLSSignature, hybrid: &HybridSignature) -> Vec<u8> {
    [TaggedBase64::from(bls).value(), hybrid_bytes(hybrid)].concat()
}

/// The bytes under the bare BLS aggregate's tag, then the hybrid signatures joined end to end.
fn dual_certificate_bytes(aggregate: &BLSSignature, certificate: &HybridQc) -> Vec<u8> {
    let mut bytes = TaggedBase64::from(aggregate).value();
    for signature in hybrid_signatures(certificate) {
        bytes.extend_from_slice(&hybrid_bytes(&signature));
    }
    bytes
}

/// The SLH-DSA signature's bytes, then the Ed448 signature's.
fn hybrid_bytes(signature: &HybridSignature) -> Vec<u8> {
    [signature.slh_dsa().as_bytes(), signature.ed448().as_bytes()].concat()
}

/// The hybrid signatures of `certificate`, in the order of its signer bits.
fn hybrid_signatures(certificate: &HybridQc) -> Vec<HybridSignature> {
    assert_eq!(
        certificate.slh_dsa().signatures().len(),
        certificate.ed448_signatures().len()
    );
    certificate
        .slh_dsa()
        .signatures()
        .iter()
        .zip(certificate.ed448_signatures())
        .map(|(slh_dsa, ed448)| HybridSignature::new(slh_dsa.clone(), ed448.clone()))
        .collect()
}

/// The BLS and the hybrid signature of `MESSAGE` by `validator`, each made by its bare key.
fn signature_halves(validator: &ConsensusPrivKey) -> (BLSSignature, HybridSignature) {
    let Sig::Bls(bls) = BLSPubKey::sign(validator, MESSAGE, SchemeId::Bls).unwrap() else {
        panic!("a BLS key signs in the BLS form");
    };
    let hybrid = validator.hybrid().unwrap().sign(MESSAGE).unwrap();
    (bls, hybrid)
}

/// The BLS aggregate and the hybrid certificate of `MESSAGE` by the `SIGNERS`, each assembled by
/// its bare scheme over the table of `STAKES`, with the same signer bits.
fn certificate_halves(validators: &[ConsensusPrivKey]) -> (BLSSignature, HybridQc) {
    let halves: BTreeMap<_, _> = SIGNERS
        .iter()
        .map(|&index| (index, signature_halves(&validators[index])))
        .collect();

    let bls_entries = table(validators, |validator| BLSPubKey::from(validator.bls()));
    let bls_signatures = halves
        .iter()
        .map(|(&index, (bls, _))| (index, Sig::Bls(bls.clone())))
        .collect();
    let bls_params = BLSPubKey::public_parameter(&bls_entries, U256::from(THRESHOLD));
    let Qc::Bls(aggregate, bls_signers) =
        BLSPubKey::assemble(&bls_params, &bls_signatures).unwrap()
    else {
        panic!("a BLS key assembles the BLS form");
    };

    let hybrid_entries = table(validators, |validator| {
        validator.hybrid().unwrap().public_key()
    });
    let hybrid_signatures = halves
        .iter()
        .map(|(&index, (_, hybrid))| (index, hybrid.clone()))
        .collect();
    let certificate = HybridQc::assemble(
        &HybridQcParams {
            entries: &hybrid_entries,
            threshold: U256::from(THRESHOLD),
        },
        &hybrid_signatures,
    )
    .unwrap();

    assert_eq!(bls_signers.as_bitslice(), certificate.signers());
    (aggregate, certificate)
}

/// The hybrid certificate of `MESSAGE` by the `SIGNERS`, assembled by the bare hybrid type over
/// the table of `STAKES`.
fn hybrid_certificate(validators: &[ConsensusPrivKey]) -> HybridQc {
    let entries = table(validators, |validator| {
        validator.hybrid().unwrap().public_key()
    });
    let signatures = SIGNERS
        .iter()
        .map(|&index| {
            let signature = validators[index].hybrid().unwrap().sign(MESSAGE).unwrap();
            (index, signature)
        })
        .collect();
    HybridQc::assemble(
        &HybridQcParams {
            entries: &entries,
            threshold: U256::from(THRESHOLD),
        },
        &signatures,
    )
    .unwrap()
}

fn table<K>(
    validators: &[ConsensusPrivKey],
    key: impl Fn(&ConsensusPrivKey) -> K,
) -> Vec<StakeTableEntry<K>> {
    validators
        .iter()
        .zip(STAKES)
        .map(|(validator, stake)| StakeTableEntry {
            stake_key: key(validator),
            stake_amount: U256::from(stake),
        })
        .collect()
}

/// One bit per entry of the table of `STAKES`, set at `signers`.
fn bits_of(signers: &[usize]) -> BitVec {
    let mut bits = bitvec![0; STAKES.len()];
    for &index in signers {
        bits.set(index, true);
    }
    bits
}

fn upgrade_data(old_version: Version, new_version: Version) -> UpgradeProposalData2 {
    UpgradeProposalData2 {
        old_version,
        new_version,
        decide_by: ViewNumber::new(10),
        new_version_hash: vec![1; 32],
        old_version_last_view: ViewNumber::new(19),
        new_version_first_view: ViewNumber::new(20),
        epoch: EpochNumber::new(1),
    }
}

/// The validators of the stake tables, one for each of `STAKES`.
fn validators() -> Vec<ConsensusPrivKey> {
    (0..STAKES.len()).map(validator).collect()
}

/// A private key with the BLS secret of `generated_from_seed_indexed`, a seeded SLH-DSA secret and
/// a seeded Ed448 secret.
fn validator(index: usize) -> ConsensusPrivKey {
    let (_, bls_only) = BLSPubKey::generated_from_seed_indexed([0; 32], index as u64);
    let slh_dsa = SlhDsaPrivKey::from_seed(&[index as u8 + 1; 48]).unwrap();
    let ed448 = Ed448PrivKey::try_from(&[index as u8 + 1; Ed448PrivKey::LEN][..]).unwrap();
    ConsensusPrivKey::new(bls_only.bls().clone(), Some(slh_dsa)).with_ed448(Some(ed448))
}
