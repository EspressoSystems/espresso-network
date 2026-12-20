//! The dual forms with an Ed448 half: a vote for an upgrade that crosses the signing version
//! carries a BLS signature and a hybrid signature (an SLH-DSA and an Ed448 signature of the
//! labelled data), and its certificate holds the BLS aggregate and a hybrid certificate.
//!
//! The tests check what `sign_dual`, `validate_dual`, `assemble` and `check_dual` do with the
//! hybrid half, that both halves of it count against the registered SLH-DSA and Ed448 key pair,
//! and the tags, tagged, serde and commitment forms of the dual signature and certificate.

use std::{collections::BTreeMap, fmt::Debug};

use alloy_primitives::U256;
use bincode::Options;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{
        ConsensusDecodeError, ConsensusPrivKey, ConsensusQc, ConsensusSignature,
        PLACEHOLDER_SIGNATURE_TAG,
    },
    ed448::{Ed448PrivKey, Ed448PubKey, Ed448Signature},
    hybrid::{self, HybridPubKey, HybridQc, HybridQcParams, HybridSignature},
    qc::QcParams,
    signature_key::{BLSPubKey, BLSSignature},
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey, SlhDsaPubKey},
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use tagged_base64::{Tagged, TaggedBase64};

type Entry = StakeTableEntry<ConsensusPubKey>;
type Sig = ConsensusSignature;
type Qc = ConsensusQc;

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"dual vote with an Ed448 half!!!!";
const OTHER_MESSAGE: &[u8; 32] = &[9; 32];
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;
/// Not in the stake table, and holds keys of its own.
const OUTSIDER: usize = 7;
const DUAL_SIGNATURE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_ED448_SIG";
const DUAL_CERTIFICATE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_ED448_QC";
/// The tags of the dual forms whose SLH-DSA half had no Ed448 half beside it.
const OLD_DUAL_SIGNATURE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_SIG";
const OLD_DUAL_CERTIFICATE_TAG: &str = "BLS_SLH_DSA_SHA2_128F_QC";

// 1. sign_dual

#[test]
fn sign_dual_signs_with_the_bls_secret_and_the_hybrid_secret() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();
    let Sig::Dual(bls, hybrid) = &signature else {
        panic!("not the dual form: {signature:?}");
    };
    assert!(bls_form(&own).validate(&Sig::Bls(bls.clone()), MESSAGE));
    pair_key(&own).verify(MESSAGE, hybrid).unwrap();
}

/// Each half of the hybrid half signs the label and the data, as `HybridPrivKey::sign` does, so
/// neither verifies as a bare signature of the data.
#[test]
fn sign_dual_hybrid_half_signs_the_labelled_data() {
    let own = validator(0);
    let labelled = [hybrid::LABEL, MESSAGE].concat();

    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();
    let Sig::Dual(_, hybrid) = &signature else {
        panic!("not the dual form: {signature:?}");
    };
    slh_dsa_key(&own)
        .verify(&labelled, hybrid.slh_dsa())
        .unwrap();
    ed448_key(&own).verify(&labelled, hybrid.ed448()).unwrap();
    assert!(slh_dsa_key(&own).verify(MESSAGE, hybrid.slh_dsa()).is_err());
    assert!(ed448_key(&own).verify(MESSAGE, hybrid.ed448()).is_err());
}

#[test]
fn sign_dual_fails_without_both_the_slh_dsa_and_the_ed448_secret() {
    for (case, private_key) in partial_keys(0) {
        let result = ConsensusPubKey::sign_dual(&private_key, MESSAGE);
        assert!(result.is_err(), "{case}: {result:?}");
    }
}

// 2. validate_dual

#[test]
fn validate_dual_accepts_a_bls_and_a_hybrid_signature_under_the_registered_pair() {
    let own = validator(0);

    assert!(bls_form(&own).validate_dual(&pair_form(&own), &dual_signature(&own), MESSAGE));
}

#[test]
fn validate_dual_accepts_the_signature_of_sign_dual() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();
    assert!(bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

/// The registered pair holds the signer's SLH-DSA key but another Ed448 key.
#[test]
fn validate_dual_rejects_a_registered_pair_with_another_ed448_key() {
    let own = validator(0);
    let signature = dual_signature(&own);
    assert!(bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));

    let registered = ConsensusPubKey::SlhDsa(HybridPubKey::new(
        slh_dsa_key(&own),
        ed448_key(&validator(OUTSIDER)),
    ));
    assert!(!bls_form(&own).validate_dual(&registered, &signature, MESSAGE));
}

/// The BLS and SLH-DSA halves are the signer's, the Ed448 half another key's signature of the
/// same data.
#[test]
fn validate_dual_rejects_an_ed448_half_of_another_key() {
    let own = validator(0);
    let hybrid = HybridSignature::new(
        hybrid_signature(&own, MESSAGE).slh_dsa().clone(),
        hybrid_signature(&validator(OUTSIDER), MESSAGE)
            .ed448()
            .clone(),
    );
    let signature = Sig::Dual(bls_signature(&own, MESSAGE), hybrid);

    assert!(!bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

/// The BLS and Ed448 halves are the signer's, the SLH-DSA half another key's signature of the
/// same data.
#[test]
fn validate_dual_rejects_an_slh_dsa_half_of_another_key() {
    let own = validator(0);
    let hybrid = HybridSignature::new(
        hybrid_signature(&validator(OUTSIDER), MESSAGE)
            .slh_dsa()
            .clone(),
        hybrid_signature(&own, MESSAGE).ed448().clone(),
    );
    let signature = Sig::Dual(bls_signature(&own, MESSAGE), hybrid);

    assert!(!bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

/// Every half is the signer's, but the Ed448 half signs other data.
#[test]
fn validate_dual_rejects_an_ed448_half_of_other_data() {
    let own = validator(0);
    let hybrid = HybridSignature::new(
        hybrid_signature(&own, MESSAGE).slh_dsa().clone(),
        hybrid_signature(&own, OTHER_MESSAGE).ed448().clone(),
    );
    let signature = Sig::Dual(bls_signature(&own, MESSAGE), hybrid);

    assert!(!bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

/// The hybrid half's SLH-DSA and Ed448 signatures sign the data without the label.
#[test]
fn validate_dual_rejects_hybrid_halves_without_the_label() {
    let own = validator(0);
    let unlabelled = HybridSignature::new(
        own.slh_dsa().unwrap().sign(MESSAGE).unwrap(),
        own.ed448().unwrap().sign(MESSAGE).unwrap(),
    );
    let signature = Sig::Dual(bls_signature(&own, MESSAGE), unlabelled);

    assert!(!bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

// 3. assemble

/// The bits are the map's indices, the aggregate is the one the BLS halves assemble into, and the
/// hybrid certificate holds one hybrid signature for each signer, in index order.
#[test]
fn bls_table_assembles_dual_signatures_into_the_bls_aggregate_and_a_hybrid_certificate() {
    let validators = validators();
    let entries = bls_table(&validators);
    let signatures = dual_signatures(&validators, &SIGNERS);

    let qc = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures).unwrap();
    let Qc::Dual(aggregate, certificate) = &qc else {
        panic!("not the dual form: {qc:?}");
    };
    assert_eq!(*aggregate, bls_aggregate(&validators, &SIGNERS));
    assert_eq!(certificate.signers(), bits_of(&SIGNERS).as_bitslice());
    assert_eq!(qc.signer_bits(), bits_of(&SIGNERS).as_bitslice());
    assert_eq!(certificate.ed448_signatures().len(), SIGNERS.len());
    assert_eq!(certificate.slh_dsa().signatures().len(), SIGNERS.len());
    for (position, &index) in SIGNERS.iter().enumerate() {
        let Sig::Dual(_, expected) = &signatures[&index] else {
            unreachable!()
        };
        assert_eq!(
            &certificate.slh_dsa().signatures()[position],
            expected.slh_dsa(),
            "signer {index}"
        );
        assert_eq!(
            &certificate.ed448_signatures()[position],
            expected.ed448(),
            "signer {index}"
        );
    }
}

/// Assembling checks no signature: a vote whose Ed448 half is another key's still assembles, with
/// that half in the certificate.
#[test]
fn bls_table_assembles_a_dual_signature_with_an_ed448_half_of_another_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let mut signatures = dual_signatures(&validators, &SIGNERS);
    let forged = forged_ed448_signature(&validators[SIGNERS[1]], MESSAGE);
    let Sig::Dual(_, forged_hybrid) = &forged else {
        unreachable!()
    };
    let forged_ed448 = forged_hybrid.ed448().clone();
    signatures.insert(SIGNERS[1], forged);

    let qc = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures).unwrap();
    let Qc::Dual(_, certificate) = &qc else {
        panic!("not the dual form: {qc:?}");
    };
    assert_eq!(certificate.ed448_signatures()[1], forged_ed448);
}

// 4. check_dual

#[test]
fn check_dual_accepts_a_dual_certificate_of_hybrid_signatures_against_the_registered_pairs() {
    let validators = validators();
    let entries = bls_table(&validators);

    ConsensusPubKey::check_dual(
        &params(&entries, THRESHOLD),
        &registered_keys(&validators),
        MESSAGE,
        &dual_certificate(&validators, &honest_signatures(&validators)),
    )
    .unwrap();
}

#[test]
fn check_dual_accepts_the_certificate_assemble_gives() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = ConsensusPubKey::assemble(&params, &dual_signatures(&validators, &SIGNERS)).unwrap();

    ConsensusPubKey::check_dual(&params, &registered_keys(&validators), MESSAGE, &qc).unwrap();
}

/// The second signer's SLH-DSA half is its own, its Ed448 half another key's signature of the
/// same data.
#[test]
fn check_dual_rejects_a_signer_whose_ed448_half_is_another_keys() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let registered = registered_keys(&validators);
    let honest = dual_certificate(&validators, &honest_signatures(&validators));
    ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &honest).unwrap();

    let mut signatures = honest_signatures(&validators);
    let own = signatures[&SIGNERS[1]].clone();
    let other = hybrid_signature(&validator(OUTSIDER), MESSAGE);
    signatures.insert(
        SIGNERS[1],
        HybridSignature::new(own.slh_dsa().clone(), other.ed448().clone()),
    );
    let qc = dual_certificate(&validators, &signatures);

    let result = ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The pair registered for the second signer holds its SLH-DSA key and another Ed448 key, so its
/// own Ed448 signature is not the registered key's.
#[test]
fn check_dual_rejects_a_signer_registered_with_another_ed448_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = dual_certificate(&validators, &honest_signatures(&validators));
    let mut registered = registered_keys(&validators);
    ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc).unwrap();

    registered[SIGNERS[1]] = Some(ConsensusPubKey::SlhDsa(HybridPubKey::new(
        slh_dsa_key(&validators[SIGNERS[1]]),
        ed448_key(&validator(OUTSIDER)),
    )));
    let result = ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

// 5. The tags.

#[test]
fn dual_tags_name_the_ed448_half_and_differ_from_every_other_consensus_tag() {
    assert_eq!(
        <ConsensusParameterSet as ParameterSet>::DUAL_SIGNATURE_TAG,
        DUAL_SIGNATURE_TAG
    );
    assert_eq!(
        <ConsensusParameterSet as ParameterSet>::DUAL_CERTIFICATE_TAG,
        DUAL_CERTIFICATE_TAG
    );

    let others = [
        BLSSignature::tag(),
        BLSPubKey::tag(),
        <ConsensusParameterSet as ParameterSet>::PUBLIC_KEY_TAG.to_string(),
        <ConsensusParameterSet as ParameterSet>::SECRET_KEY_TAG.to_string(),
        <ConsensusParameterSet as ParameterSet>::SIGNATURE_TAG.to_string(),
        <ConsensusParameterSet as ParameterSet>::CERTIFICATE_TAG.to_string(),
        HybridPubKey::TAG.to_string(),
        HybridSignature::TAG.to_string(),
        HybridQc::TAG.to_string(),
        Ed448PubKey::TAG.to_string(),
        Ed448PrivKey::TAG.to_string(),
        Ed448Signature::TAG.to_string(),
        PLACEHOLDER_SIGNATURE_TAG.to_string(),
        OLD_DUAL_SIGNATURE_TAG.to_string(),
        OLD_DUAL_CERTIFICATE_TAG.to_string(),
    ];
    assert_ne!(DUAL_SIGNATURE_TAG, DUAL_CERTIFICATE_TAG);
    for other in others {
        assert_ne!(other, DUAL_SIGNATURE_TAG);
        assert_ne!(other, DUAL_CERTIFICATE_TAG);
    }
}

// 6. The dual signature's encodings.

/// The value is the bytes under the bare BLS signature's own tag, then the hybrid signature's
/// bytes: its SLH-DSA bytes, then its Ed448 bytes.
#[test]
fn dual_signature_tagged_base64_is_the_bls_bytes_then_the_slh_dsa_and_ed448_bytes() {
    let own = validator(0);
    let bls = bls_signature(&own, MESSAGE);
    let hybrid = hybrid_signature(&own, MESSAGE);
    let value = Sig::Dual(bls.clone(), hybrid.clone());

    let tagged = TaggedBase64::from(&value);
    assert_eq!(tagged.tag(), DUAL_SIGNATURE_TAG);
    assert_eq!(tagged.value(), dual_signature_bytes(&bls, &hybrid));
    assert_eq!(
        tagged.value()[TaggedBase64::from(&bls).value().len()..],
        [hybrid.slh_dsa().as_bytes(), hybrid.ed448().as_bytes()].concat()
    );
    assert_eq!(Sig::try_from(&tagged).unwrap(), value);
}

#[test]
fn dual_signature_round_trips() {
    let own = validator(0);
    let value = Sig::Dual(
        bls_signature(&own, MESSAGE),
        hybrid_signature(&own, MESSAGE),
    );

    let tagged = TaggedBase64::from(&value);
    let parsed = TaggedBase64::parse(&tagged.to_string()).unwrap();
    assert_eq!(Sig::try_from(&parsed).unwrap(), value, "TaggedBase64");
    assert_round_trips(&value);
}

/// Neither the value of the new form nor that of the form without an Ed448 half decodes under
/// the tag of the form without an Ed448 half.
#[test]
fn dual_signature_under_the_old_tag_does_not_decode() {
    let own = validator(0);
    let bls = bls_signature(&own, MESSAGE);
    let hybrid = hybrid_signature(&own, MESSAGE);
    let without_ed448 = [
        TaggedBase64::from(&bls).value().as_slice(),
        hybrid.slh_dsa().as_bytes(),
    ]
    .concat();

    for (case, value) in [
        ("with an Ed448 half", dual_signature_bytes(&bls, &hybrid)),
        ("without an Ed448 half", without_ed448),
    ] {
        let tagged = TaggedBase64::new(OLD_DUAL_SIGNATURE_TAG, &value).unwrap();
        let result = Sig::try_from(&tagged);
        assert!(result.is_err(), "{case}: {result:?}");
        assert_does_not_decode_as::<Sig, _>(&tagged);
    }
}

/// The BLS bytes, then the SLH-DSA bytes only, under the dual signature's tag are malformed, while
/// the same bytes followed by the Ed448 bytes decode.
#[test]
fn dual_signature_without_its_ed448_half_does_not_decode() {
    let own = validator(0);
    let bls = bls_signature(&own, MESSAGE);
    let hybrid = hybrid_signature(&own, MESSAGE);
    let whole =
        TaggedBase64::new(DUAL_SIGNATURE_TAG, &dual_signature_bytes(&bls, &hybrid)).unwrap();
    assert_eq!(
        Sig::try_from(&whole).unwrap(),
        Sig::Dual(bls.clone(), hybrid.clone())
    );

    let tagged = TaggedBase64::new(
        DUAL_SIGNATURE_TAG,
        &[
            TaggedBase64::from(&bls).value().as_slice(),
            hybrid.slh_dsa().as_bytes(),
        ]
        .concat(),
    )
    .unwrap();
    assert_malformed_dual_signature(&tagged);
}

/// The value without its last byte is malformed, while the whole value decodes.
#[test]
fn dual_signature_one_byte_short_does_not_decode() {
    let own = validator(0);
    let bls = bls_signature(&own, MESSAGE);
    let hybrid = hybrid_signature(&own, MESSAGE);
    let bytes = dual_signature_bytes(&bls, &hybrid);
    let whole = TaggedBase64::new(DUAL_SIGNATURE_TAG, &bytes).unwrap();
    assert_eq!(Sig::try_from(&whole).unwrap(), Sig::Dual(bls, hybrid));

    let tagged = TaggedBase64::new(DUAL_SIGNATURE_TAG, &bytes[..bytes.len() - 1]).unwrap();
    assert_malformed_dual_signature(&tagged);
}

// 7. The dual certificate's encodings.

/// The first element holds the BLS aggregate's bytes, then each signer's SLH-DSA bytes and Ed448
/// bytes in signer order; the second is the signer bits.
#[test]
fn dual_certificate_encodes_as_the_pair_of_its_tagged_base64_and_signer_bits() {
    let validators = validators();
    let aggregate = bls_aggregate(&validators, &SIGNERS);
    let certificate = hybrid_certificate(&validators, &honest_signatures(&validators));
    let mut value = TaggedBase64::from(&aggregate).value();
    for (slh_dsa, ed448) in certificate
        .slh_dsa()
        .signatures()
        .iter()
        .zip(certificate.ed448_signatures())
    {
        value.extend_from_slice(slh_dsa.as_bytes());
        value.extend_from_slice(ed448.as_bytes());
    }
    let expected = (
        TaggedBase64::new(DUAL_CERTIFICATE_TAG, &value).unwrap(),
        certificate.signers().to_bitvec(),
    );

    assert_encodes_like(&Qc::Dual(aggregate, certificate), &expected);
}

#[test]
fn dual_certificate_round_trips() {
    let validators = validators();

    assert_round_trips(&dual_certificate(
        &validators,
        &honest_signatures(&validators),
    ));
}

/// One hybrid signature short, or one too many, for the set bits is malformed, while one for
/// each set bit decodes.
#[test]
fn dual_certificate_with_a_signature_count_other_than_its_signers_does_not_decode() {
    let validators = validators();
    let aggregate = bls_aggregate(&validators, &SIGNERS);
    let signatures = honest_signatures(&validators);
    let [first, second] = SIGNERS.map(|index| &signatures[&index]);
    let pair_of = |signatures: &[&HybridSignature]| {
        let mut bytes = TaggedBase64::from(&aggregate).value();
        for signature in signatures {
            bytes.extend_from_slice(&signature.to_bytes());
        }
        (
            TaggedBase64::new(DUAL_CERTIFICATE_TAG, &bytes).unwrap(),
            bits_of(&SIGNERS),
        )
    };
    let whole = serde_json::to_string(&pair_of(&[first, second])).unwrap();
    assert_eq!(
        serde_json::from_str::<Qc>(&whole).unwrap(),
        dual_certificate(&validators, &signatures)
    );

    for (case, pair) in [
        ("one short", pair_of(&[first])),
        ("one too many", pair_of(&[first, second, second])),
    ] {
        assert_does_not_decode_as::<Qc, _>(&pair);
        let json = serde_json::to_string(&pair).unwrap();
        let error = serde_json::from_str::<Qc>(&json).unwrap_err();
        let malformed = format!("malformed {DUAL_CERTIFICATE_TAG} value");
        assert!(error.to_string().contains(&malformed), "{case}: {error}");
    }
}

/// The value of a certificate of the new form does not decode under the tag of the form without
/// Ed448 halves.
#[test]
fn dual_certificate_under_the_old_tag_does_not_decode() {
    let validators = validators();
    let aggregate = bls_aggregate(&validators, &SIGNERS);
    let signatures = honest_signatures(&validators);
    let mut value = TaggedBase64::from(&aggregate).value();
    for index in SIGNERS {
        value.extend_from_slice(&signatures[&index].to_bytes());
    }
    let pair = (
        TaggedBase64::new(OLD_DUAL_CERTIFICATE_TAG, &value).unwrap(),
        bits_of(&SIGNERS),
    );

    assert_does_not_decode_as::<Qc, _>(&pair);
}

// 8. The commitment.

/// The certificates hold the same aggregate and SLH-DSA halves; only the second signer's Ed448
/// signature differs.
#[test]
fn dual_certificates_that_differ_in_one_ed448_signature_have_different_commitment_bytes() {
    let validators = validators();
    let honest = honest_signatures(&validators);
    let mut other = honest.clone();
    let own = honest[&SIGNERS[1]].clone();
    other.insert(
        SIGNERS[1],
        HybridSignature::new(
            own.slh_dsa().clone(),
            hybrid_signature(&validator(OUTSIDER), MESSAGE)
                .ed448()
                .clone(),
        ),
    );
    let first = dual_certificate(&validators, &honest);
    let second = dual_certificate(&validators, &other);
    let (Qc::Dual(first_aggregate, first_hybrid), Qc::Dual(second_aggregate, second_hybrid)) =
        (&first, &second)
    else {
        unreachable!()
    };
    assert_eq!(first_aggregate, second_aggregate);
    assert_eq!(first_hybrid.slh_dsa(), second_hybrid.slh_dsa());
    assert_ne!(
        first_hybrid.ed448_signatures(),
        second_hybrid.ed448_signatures()
    );

    assert_ne!(first.commitment_bytes(), second.commitment_bytes());
    assert_ne!(
        ConsensusPubKey::commitment_bytes(&first),
        ConsensusPubKey::commitment_bytes(&second)
    );
}

/// The BLS certificate of the same aggregate and bits, and the hybrid certificate of the same
/// hybrid signatures, each give other bytes than the dual certificate.
#[test]
fn dual_certificate_commitment_bytes_differ_from_the_bls_and_the_hybrid_certificates() {
    let validators = validators();
    let aggregate = bls_aggregate(&validators, &SIGNERS);
    let certificate = hybrid_certificate(&validators, &honest_signatures(&validators));
    let bls = Qc::Bls(aggregate.clone(), certificate.signers().to_bitvec());
    let hybrid = Qc::SlhDsa(certificate.clone());

    let bytes = Qc::Dual(aggregate, certificate).commitment_bytes();
    assert_ne!(bytes, bls.commitment_bytes());
    assert_ne!(bytes, hybrid.commitment_bytes());
}

/// The dual certificate of `MESSAGE` by the `SIGNERS`: the aggregate the bare BLS key assembles,
/// and the hybrid certificate the bare hybrid type assembles from `signatures`, which it does not
/// check.
fn dual_certificate(
    validators: &[ConsensusPrivKey],
    signatures: &BTreeMap<usize, HybridSignature>,
) -> ConsensusQc {
    Qc::Dual(
        bls_aggregate(validators, &SIGNERS),
        hybrid_certificate(validators, signatures),
    )
}

/// The hybrid certificate of `signatures`, each under its signer's index, assembled by the bare
/// hybrid type over the validators' pairs at `THRESHOLD`.
fn hybrid_certificate(
    validators: &[ConsensusPrivKey],
    signatures: &BTreeMap<usize, HybridSignature>,
) -> HybridQc {
    let entries = table(validators, pair_key);
    HybridQc::assemble(
        &HybridQcParams {
            entries: &entries,
            threshold: U256::from(THRESHOLD),
        },
        signatures,
    )
    .unwrap()
}

/// The hybrid signatures of `MESSAGE` by the `SIGNERS`, each by its own secrets.
fn honest_signatures(validators: &[ConsensusPrivKey]) -> BTreeMap<usize, HybridSignature> {
    SIGNERS
        .iter()
        .map(|&index| (index, hybrid_signature(&validators[index], MESSAGE)))
        .collect()
}

/// The aggregate of the BLS signatures of `MESSAGE` by `signers`, assembled by the bare BLS key.
fn bls_aggregate(validators: &[ConsensusPrivKey], signers: &[usize]) -> BLSSignature {
    let entries = table(validators, |validator| BLSPubKey::from(validator.bls()));
    let params = BLSPubKey::public_parameter(&entries, U256::ZERO);
    let signatures = signers
        .iter()
        .map(|&index| (index, Sig::Bls(bls_signature(&validators[index], MESSAGE))))
        .collect();
    let Qc::Bls(aggregate, _) = BLSPubKey::assemble(&params, &signatures).unwrap() else {
        panic!("a BLS key assembles the BLS form");
    };
    aggregate
}

/// The dual signatures of `MESSAGE` by `signers`, each under its index.
fn dual_signatures(
    validators: &[ConsensusPrivKey],
    signers: &[usize],
) -> BTreeMap<usize, ConsensusSignature> {
    signers
        .iter()
        .map(|&index| (index, dual_signature(&validators[index])))
        .collect()
}

/// The dual signature of `MESSAGE` by `validator`: its BLS signature and its hybrid signature, each
/// made by its bare key.
fn dual_signature(validator: &ConsensusPrivKey) -> ConsensusSignature {
    Sig::Dual(
        bls_signature(validator, MESSAGE),
        hybrid_signature(validator, MESSAGE),
    )
}

/// The dual signature of `message` by `signer`, but with the outsider's Ed448 signature of the
/// same data in the place of its own.
fn forged_ed448_signature(signer: &ConsensusPrivKey, message: &[u8]) -> ConsensusSignature {
    let own = hybrid_signature(signer, message);
    let other = hybrid_signature(&validator(OUTSIDER), message);
    Sig::Dual(
        bls_signature(signer, message),
        HybridSignature::new(own.slh_dsa().clone(), other.ed448().clone()),
    )
}

fn bls_signature(validator: &ConsensusPrivKey, message: &[u8]) -> BLSSignature {
    let Sig::Bls(signature) = BLSPubKey::sign(validator, message, SchemeId::Bls).unwrap() else {
        panic!("a BLS key signs in the BLS form");
    };
    signature
}

/// The hybrid signature of `message` by `validator`'s SLH-DSA and Ed448 secrets.
fn hybrid_signature(validator: &ConsensusPrivKey, message: &[u8]) -> HybridSignature {
    validator.hybrid().unwrap().sign(message).unwrap()
}

/// The bytes under the bare BLS signature's tag, then the hybrid signature's bytes.
fn dual_signature_bytes(bls: &BLSSignature, hybrid: &HybridSignature) -> Vec<u8> {
    [
        TaggedBase64::from(bls).value().as_slice(),
        &hybrid.to_bytes(),
    ]
    .concat()
}

/// The key registered for each validator of the table: its own pair of an SLH-DSA and an Ed448
/// key.
fn registered_keys(validators: &[ConsensusPrivKey]) -> Vec<Option<ConsensusPubKey>> {
    validators
        .iter()
        .map(|validator| Some(pair_form(validator)))
        .collect()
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

fn params(entries: &[Entry], threshold: u8) -> QcParams<'_, ConsensusPubKey, ()> {
    ConsensusPubKey::public_parameter(entries, U256::from(threshold))
}

/// One bit per entry of the table of `STAKES`, set at `signers`.
fn bits_of(signers: &[usize]) -> BitVec {
    let mut bits = bitvec![0; STAKES.len()];
    for &index in signers {
        bits.set(index, true);
    }
    bits
}

fn bls_table(validators: &[ConsensusPrivKey]) -> Vec<Entry> {
    table(validators, bls_form)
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

fn bls_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::Bls(BLSPubKey::from(validator.bls()))
}

fn pair_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::SlhDsa(pair_key(validator))
}

/// The pair of the public keys of `validator`'s SLH-DSA and Ed448 secrets.
fn pair_key(validator: &ConsensusPrivKey) -> HybridPubKey {
    HybridPubKey::new(slh_dsa_key(validator), ed448_key(validator))
}

fn slh_dsa_key(validator: &ConsensusPrivKey) -> SlhDsaPubKey {
    validator.slh_dsa().unwrap().public_key()
}

fn ed448_key(validator: &ConsensusPrivKey) -> Ed448PubKey {
    validator.ed448().unwrap().public_key()
}

/// Keys of validator `index` that miss the SLH-DSA secret, the Ed448 secret, or both.
fn partial_keys(index: usize) -> [(&'static str, ConsensusPrivKey); 3] {
    let full = validator(index);
    let bls = full.bls().clone();
    [
        (
            "no Ed448 secret",
            ConsensusPrivKey::new(bls.clone(), full.slh_dsa().cloned()),
        ),
        (
            "no SLH-DSA secret",
            ConsensusPrivKey::new(bls.clone(), None).with_ed448(full.ed448().cloned()),
        ),
        ("BLS secret only", ConsensusPrivKey::new(bls, None)),
    ]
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
