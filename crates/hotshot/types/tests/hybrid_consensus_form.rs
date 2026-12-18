//! The post-quantum form of the consensus types: `ConsensusPubKey::SlhDsa` holds a hybrid
//! SLH-DSA + Ed448 key, `ConsensusSignature::SlhDsa` a hybrid signature and `ConsensusQc::SlhDsa`
//! a hybrid certificate. The tests check that signing in that form needs both secrets of the pair,
//! what `validate`, `assemble`, `check` and `signers` accept over a table of pairs, the
//! commitment bytes, the byte, tagged, serde and light client forms, and that bare SLH-DSA values
//! no longer decode as that form. The dual vote of the upgrade to the signing version keeps its
//! bare SLH-DSA half, checked against the SLH-DSA half of the registered pair only.

use std::{collections::BTreeMap, fmt::Debug, str::FromStr};

use alloy_primitives::U256;
use bincode::Options;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    ed448::{Ed448PrivKey, Ed448PubKey},
    hybrid::{HybridPrivKey, HybridPubKey, HybridQc, HybridQcParams, HybridSignature},
    light_client::ToFieldsLightClientCompat,
    qc::QcParams,
    signature_key::{BLSPrivKey, BLSPubKey, BLSSignature},
    slh_dsa::{CertificateParams, SlhDsaPrivKey, SlhDsaPubKey, SlhDsaQc, SlhDsaSignature},
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::bincode_opts,
};
use serde::{Serialize, de::DeserializeOwned};
use tagged_base64::TaggedBase64;

type Entry = StakeTableEntry<ConsensusPubKey>;
type Sig = ConsensusSignature;

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"hybrid consensus form message!!!";
const OTHER_MESSAGE: &[u8; 32] = &[8; 32];
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;
/// Not in the stake table, and holds keys of its own.
const OUTSIDER: usize = 7;

// 1. Signing in the SLH-DSA form.

#[test]
fn sign_with_slh_dsa_makes_a_hybrid_signature_the_pair_verifies() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign(&own, MESSAGE, SchemeId::SlhDsa).unwrap();
    let Sig::SlhDsa(hybrid) = &signature else {
        panic!("not the SLH-DSA form: {signature:?}");
    };
    pair_key(&own).verify(MESSAGE, hybrid).unwrap();
}

#[test]
fn sign_with_slh_dsa_fails_without_both_the_slh_dsa_and_the_ed448_secret() {
    for (case, private_key) in partial_keys(0) {
        let result = ConsensusPubKey::sign(&private_key, MESSAGE, SchemeId::SlhDsa);
        assert!(result.is_err(), "{case}: {result:?}");
    }
}

// 2. The pair a private key gives.

#[test]
fn from_private_for_slh_dsa_is_the_pair_of_the_slh_dsa_and_ed448_secrets() {
    let own = validator(0);

    assert_eq!(
        ConsensusPubKey::from_private_for(&own, SchemeId::SlhDsa),
        Some(ConsensusPubKey::SlhDsa(HybridPubKey::new(
            own.slh_dsa().unwrap().public_key(),
            own.ed448().unwrap().public_key(),
        )))
    );
}

#[test]
fn from_private_for_slh_dsa_is_none_without_both_secrets() {
    for (case, private_key) in partial_keys(0) {
        assert_eq!(
            ConsensusPubKey::from_private_for(&private_key, SchemeId::SlhDsa),
            None,
            "{case}"
        );
    }
}

#[test]
fn hybrid_secret_is_the_slh_dsa_and_ed448_secrets() {
    let own = validator(0);

    let hybrid = own.hybrid();
    assert_eq!(
        hybrid,
        Some(HybridPrivKey::new(
            own.slh_dsa().unwrap().clone(),
            own.ed448().unwrap().clone(),
        ))
    );
    assert_eq!(hybrid.unwrap().public_key(), pair_key(&own));
}

#[test]
fn hybrid_secret_is_none_without_both_secrets() {
    for (case, private_key) in partial_keys(0) {
        assert_eq!(private_key.hybrid(), None, "{case}");
    }
}

// 3. Validating a signature.

#[test]
fn pair_form_accepts_its_own_hybrid_signature() {
    let own = validator(0);

    let signature = Sig::SlhDsa(hybrid_signature(&own, MESSAGE));
    assert!(pair_form(&own).validate(&signature, MESSAGE));
}

#[test]
fn pair_form_accepts_the_signature_of_sign_with_slh_dsa() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign(&own, MESSAGE, SchemeId::SlhDsa).unwrap();
    assert!(pair_form(&own).validate(&signature, MESSAGE));
}

#[test]
fn pair_form_rejects_a_signature_of_other_data() {
    let own = validator(0);
    let signature = hybrid_signature(&own, OTHER_MESSAGE);
    pair_key(&own).verify(OTHER_MESSAGE, &signature).unwrap();

    assert!(!pair_form(&own).validate(&Sig::SlhDsa(signature), MESSAGE));
}

#[test]
fn pair_form_rejects_another_pairs_signature() {
    let own = validator(0);
    let other = validator(1);
    let signature = hybrid_signature(&other, MESSAGE);
    pair_key(&other).verify(MESSAGE, &signature).unwrap();

    assert!(!pair_form(&own).validate(&Sig::SlhDsa(signature), MESSAGE));
}

/// The SLH-DSA half is the key's own, the Ed448 half another key's signature of the same data.
#[test]
fn pair_form_rejects_a_signature_with_another_keys_ed448_half() {
    let own = validator(0);
    let other = hybrid_signature(&validator(1), MESSAGE);

    let signature = HybridSignature::new(
        hybrid_signature(&own, MESSAGE).slh_dsa().clone(),
        other.ed448().clone(),
    );
    assert!(!pair_form(&own).validate(&Sig::SlhDsa(signature), MESSAGE));
}

/// The Ed448 half is the key's own, the SLH-DSA half another key's signature of the same data.
#[test]
fn pair_form_rejects_a_signature_with_another_keys_slh_dsa_half() {
    let own = validator(0);
    let other = hybrid_signature(&validator(1), MESSAGE);

    let signature = HybridSignature::new(
        other.slh_dsa().clone(),
        hybrid_signature(&own, MESSAGE).ed448().clone(),
    );
    assert!(!pair_form(&own).validate(&Sig::SlhDsa(signature), MESSAGE));
}

/// Both signatures are by the same validator, and each form accepts the one of its own form.
#[test]
fn each_form_validates_only_signatures_of_its_own_form() {
    let own = validator(0);
    let bls = bls_signature(&own, MESSAGE);
    let hybrid = Sig::SlhDsa(hybrid_signature(&own, MESSAGE));

    assert!(bls_form(&own).validate(&bls, MESSAGE), "BLS form, BLS");
    assert!(
        pair_form(&own).validate(&hybrid, MESSAGE),
        "pair form, hybrid"
    );
    assert!(
        !bls_form(&own).validate(&hybrid, MESSAGE),
        "BLS form, hybrid"
    );
    assert!(!pair_form(&own).validate(&bls, MESSAGE), "pair form, BLS");
}

// 4. The scheme of the pair form.

#[test]
fn key_from_private_for_slh_dsa_has_the_slh_dsa_scheme() {
    let own = validator(0);

    let key = ConsensusPubKey::from_private_for(&own, SchemeId::SlhDsa).unwrap();
    assert_eq!(key.scheme(), SchemeId::SlhDsa);
    assert_eq!(pair_form(&own).scheme(), SchemeId::SlhDsa);
}

// 5. Certificates over a table of pairs.

#[test]
fn pair_table_assembles_the_hybrid_certificate() {
    let validators = validators();
    let entries = pair_table(&validators);
    let signatures = hybrid_signatures(&validators, &SIGNERS);
    let bare_entries = table(&validators, pair_key);
    let expected = HybridQc::assemble(
        &HybridQcParams {
            entries: &bare_entries,
            threshold: U256::from(THRESHOLD),
        },
        &signatures,
    )
    .unwrap();

    let qc = ConsensusPubKey::assemble(
        &params(&entries, THRESHOLD),
        &consensus_signatures(signatures),
    )
    .unwrap();
    assert_eq!(qc, ConsensusQc::SlhDsa(expected));
}

#[test]
fn pair_table_checks_the_certificate_it_assembles() {
    let validators = validators();
    let entries = pair_table(&validators);
    let params = params(&entries, THRESHOLD);
    let signatures = consensus_signatures(hybrid_signatures(&validators, &SIGNERS));

    let qc = ConsensusPubKey::assemble(&params, &signatures).unwrap();
    ConsensusPubKey::check(&params, MESSAGE, &qc).unwrap();
}

#[test]
fn pair_table_signers_are_the_pair_forms_in_table_order() {
    let validators = validators();
    let entries = pair_table(&validators);
    let params = params(&entries, THRESHOLD);
    let signatures = consensus_signatures(hybrid_signatures(&validators, &SIGNERS));
    let qc = ConsensusPubKey::assemble(&params, &signatures).unwrap();

    let signers = ConsensusPubKey::signers(&params, &qc).unwrap();
    assert_eq!(signers, SIGNERS.map(|index| pair_form(&validators[index])));
}

#[test]
fn pair_table_rejects_its_certificate_over_other_data() {
    let validators = validators();
    let entries = pair_table(&validators);
    let params = params(&entries, THRESHOLD);
    let signatures = consensus_signatures(hybrid_signatures(&validators, &SIGNERS));
    let qc = ConsensusPubKey::assemble(&params, &signatures).unwrap();

    let result = ConsensusPubKey::check(&params, OTHER_MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The second signer's Ed448 half is the outsider's signature of the same data. `assemble` does
/// not verify signatures, so the certificate is built and `check` must reject it.
#[test]
fn pair_table_rejects_a_certificate_with_a_bad_ed448_half() {
    let validators = validators();
    let entries = pair_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = hybrid_signatures(&validators, &SIGNERS);
    let outsider = hybrid_signature(&validator(OUTSIDER), MESSAGE);
    let signer = SIGNERS[1];
    let bad = HybridSignature::new(
        signatures[&signer].slh_dsa().clone(),
        outsider.ed448().clone(),
    );
    signatures.insert(signer, bad);
    let qc = ConsensusPubKey::assemble(&params, &consensus_signatures(signatures)).unwrap();

    let result = ConsensusPubKey::check(&params, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The second signer's SLH-DSA half is the outsider's signature of the same data.
#[test]
fn pair_table_rejects_a_certificate_with_a_bad_slh_dsa_half() {
    let validators = validators();
    let entries = pair_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = hybrid_signatures(&validators, &SIGNERS);
    let outsider = hybrid_signature(&validator(OUTSIDER), MESSAGE);
    let signer = SIGNERS[1];
    let bad = HybridSignature::new(
        outsider.slh_dsa().clone(),
        signatures[&signer].ed448().clone(),
    );
    signatures.insert(signer, bad);
    let qc = ConsensusPubKey::assemble(&params, &consensus_signatures(signatures)).unwrap();

    let result = ConsensusPubKey::check(&params, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

// 6. Commitment bytes and signer bits.

#[test]
fn pair_certificate_commitment_bytes_and_signer_bits_are_the_hybrid_certificates() {
    let certificate = hybrid_certificate(&validators());
    let qc = ConsensusQc::SlhDsa(certificate.clone());

    assert_eq!(qc.commitment_bytes(), certificate.commitment_bytes());
    assert_eq!(
        ConsensusPubKey::commitment_bytes(&qc),
        certificate.commitment_bytes()
    );
    assert_eq!(qc.signer_bits(), certificate.signers());
    assert_eq!(ConsensusPubKey::signer_bits(&qc), certificate.signers());
}

// 7. Bytes.

#[test]
fn pair_form_to_bytes_is_the_pairs_bytes() {
    let pair = pair_key(&validator(0));

    let bytes = ConsensusPubKey::SlhDsa(pair).to_bytes();
    assert_eq!(bytes, pair.to_bytes());
    assert_eq!(bytes.len(), 89);
}

#[test]
fn from_bytes_of_the_pairs_bytes_is_the_pair_form() {
    let pair = pair_key(&validator(0));

    let key = ConsensusPubKey::from_bytes(&pair.to_bytes()).unwrap();
    assert_eq!(key, ConsensusPubKey::SlhDsa(pair));
}

/// The bytes carry no tag, so `from_bytes` tells the forms apart by length.
#[test]
fn both_forms_round_trip_through_bytes() {
    let own = validator(0);

    for key in [bls_form(&own), pair_form(&own)] {
        assert_eq!(ConsensusPubKey::from_bytes(&key.to_bytes()).unwrap(), key);
    }
}

#[test]
fn bare_slh_dsa_key_bytes_do_not_decode_as_the_slh_dsa_form() {
    let bare = slh_dsa_key(&validator(0));

    let result = ConsensusPubKey::from_bytes(bare.as_bytes());
    assert!(
        !matches!(result, Ok(ConsensusPubKey::SlhDsa(_))),
        "{result:?}"
    );
}

// 8. Tagged and serde forms.

#[test]
fn pair_form_tagged_base64_is_the_pairs() {
    let pair = pair_key(&validator(0));

    let tagged = TaggedBase64::from(&ConsensusPubKey::SlhDsa(pair));
    assert_eq!(tagged.tag(), HybridPubKey::TAG);
    assert_eq!(tagged, TaggedBase64::from(&pair));
}

#[test]
fn pair_form_display_and_debug_are_the_pairs_tagged_base64() {
    let pair = pair_key(&validator(0));
    let key = ConsensusPubKey::SlhDsa(pair);
    let expected = TaggedBase64::from(&pair).to_string();

    assert_eq!(key.to_string(), expected);
    assert_eq!(format!("{key:?}"), expected);
}

#[test]
fn pairs_tagged_base64_and_its_string_parse_as_the_pair_form() {
    let pair = pair_key(&validator(0));
    let tagged = TaggedBase64::from(&pair);

    assert_eq!(
        ConsensusPubKey::try_from(&tagged).unwrap(),
        ConsensusPubKey::SlhDsa(pair)
    );
    assert_eq!(
        ConsensusPubKey::from_str(&tagged.to_string()).unwrap(),
        ConsensusPubKey::SlhDsa(pair)
    );
}

#[test]
fn pair_form_encodes_as_the_bare_pair() {
    let pair = pair_key(&validator(0));

    assert_encodes_like(&ConsensusPubKey::SlhDsa(pair), &pair);
}

#[test]
fn pair_form_round_trips_through_json_and_bincode() {
    assert_round_trips(&pair_form(&validator(0)));
}

#[test]
fn bare_slh_dsa_key_does_not_parse_as_a_consensus_key() {
    let bare = slh_dsa_key(&validator(0));
    let tagged = TaggedBase64::from(&bare);

    let result = ConsensusPubKey::try_from(&tagged);
    assert!(result.is_err(), "TaggedBase64: {result:?}");
    let result = ConsensusPubKey::from_str(&tagged.to_string());
    assert!(result.is_err(), "string: {result:?}");
    assert_does_not_decode_as::<ConsensusPubKey, _>(&bare);
}

#[test]
fn hybrid_signature_form_tagged_base64_is_the_bare_hybrid_signatures() {
    let signature = hybrid_signature(&validator(0), MESSAGE);

    let tagged = TaggedBase64::from(&Sig::SlhDsa(signature.clone()));
    assert_eq!(tagged.tag(), HybridSignature::TAG);
    assert_eq!(tagged, TaggedBase64::from(&signature));
}

#[test]
fn hybrid_signature_form_encodes_as_the_bare_hybrid_signature() {
    let signature = hybrid_signature(&validator(0), MESSAGE);

    assert_encodes_like(&Sig::SlhDsa(signature.clone()), &signature);
}

#[test]
fn hybrid_signature_form_round_trips_through_tagged_base64_json_and_bincode() {
    let signature = Sig::SlhDsa(hybrid_signature(&validator(0), MESSAGE));

    let tagged = TaggedBase64::from(&signature);
    assert_eq!(Sig::try_from(&tagged).unwrap(), signature);
    assert_round_trips(&signature);
}

#[test]
fn bare_slh_dsa_signature_does_not_decode_as_a_consensus_signature() {
    let bare = validator(0).slh_dsa().unwrap().sign(MESSAGE).unwrap();

    let result = Sig::try_from(&TaggedBase64::from(&bare));
    assert!(result.is_err(), "TaggedBase64: {result:?}");
    assert_does_not_decode_as::<Sig, _>(&bare);
}

#[test]
fn hybrid_certificate_form_encodes_as_the_bare_hybrid_certificate() {
    let certificate = hybrid_certificate(&validators());

    assert_encodes_like(&ConsensusQc::SlhDsa(certificate.clone()), &certificate);
}

#[test]
fn bare_hybrid_certificate_decodes_as_the_hybrid_certificate_form() {
    let certificate = hybrid_certificate(&validators());

    assert_decodes_as(&certificate, &ConsensusQc::SlhDsa(certificate.clone()));
}

#[test]
fn hybrid_certificate_form_round_trips_through_json_and_bincode() {
    assert_round_trips(&ConsensusQc::SlhDsa(hybrid_certificate(&validators())));
}

#[test]
fn bare_slh_dsa_certificate_does_not_decode_as_a_consensus_certificate() {
    let certificate = bare_slh_dsa_certificate(&validators());

    assert_does_not_decode_as::<ConsensusQc, _>(&certificate);
}

// 9. Light client fields.

#[test]
fn pair_form_fields_are_the_pairs() {
    let pair = pair_key(&validator(0));

    assert_eq!(ConsensusPubKey::SlhDsa(pair).to_fields(), pair.to_fields());
}

// 10. The dual vote of the upgrade to the signing version.

#[test]
fn validate_dual_accepts_a_dual_vote_under_the_registered_pair() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();
    assert!(bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

/// A dual vote carries a BLS and a bare SLH-DSA signature, so a key without an Ed448 secret signs
/// it, and the pair registered for the validator accepts it.
#[test]
fn dual_vote_of_a_key_without_an_ed448_secret_validates_under_the_registered_pair() {
    let own = validator(0);
    let without_ed448 = slh_dsa_only(0);

    let signature = ConsensusPubKey::sign_dual(&without_ed448, MESSAGE).unwrap();
    let Sig::Dual(bls, slh_dsa) = &signature else {
        panic!("not the dual form: {signature:?}");
    };
    assert!(bls_key(&own).validate(&Sig::Bls(bls.clone()), MESSAGE));
    slh_dsa_key(&own).verify(MESSAGE, slh_dsa).unwrap();
    assert!(bls_form(&own).validate_dual(&pair_form(&own), &signature, MESSAGE));
}

/// The registered pair's Ed448 half is another validator's: the dual vote holds no Ed448 half, so
/// only the SLH-DSA half of the pair counts.
#[test]
fn validate_dual_ignores_the_ed448_half_of_the_registered_pair() {
    let own = validator(0);
    let other = validator(1);
    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();

    let registered =
        ConsensusPubKey::SlhDsa(HybridPubKey::new(slh_dsa_key(&own), ed448_key(&other)));
    assert!(bls_form(&own).validate_dual(&registered, &signature, MESSAGE));
}

#[test]
fn validate_dual_rejects_a_registered_pair_with_another_slh_dsa_half() {
    let own = validator(0);
    let other = validator(1);
    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();

    let registered =
        ConsensusPubKey::SlhDsa(HybridPubKey::new(slh_dsa_key(&other), ed448_key(&own)));
    assert!(!bls_form(&own).validate_dual(&registered, &signature, MESSAGE));
}

// 11. The dual certificate.

#[test]
fn check_dual_accepts_a_dual_certificate_against_the_registered_pairs() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = ConsensusPubKey::assemble(&params, &dual_signatures(&validators, &SIGNERS)).unwrap();

    ConsensusPubKey::check_dual(&params, &registered_pairs(&validators), MESSAGE, &qc).unwrap();
}

#[test]
fn check_dual_rejects_a_signer_registered_with_another_slh_dsa_half() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = ConsensusPubKey::assemble(&params, &dual_signatures(&validators, &SIGNERS)).unwrap();
    let mut registered = registered_pairs(&validators);
    let signer = &validators[SIGNERS[1]];
    registered[SIGNERS[1]] = Some(ConsensusPubKey::SlhDsa(HybridPubKey::new(
        slh_dsa_key(&validator(OUTSIDER)),
        ed448_key(signer),
    )));

    let result = ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The second signer's pair has the first signer's SLH-DSA half and its own Ed448 half, and its
/// vote copies the first signer's SLH-DSA half. The two pairs differ, and each vote validates
/// under its pair, but one SLH-DSA key must not count twice: signers are told apart by the
/// SLH-DSA half of their pairs.
#[test]
fn check_dual_rejects_two_signers_whose_pairs_share_an_slh_dsa_half() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let [first, second] = SIGNERS.map(|index| &validators[index]);
    let (first_bls, shared) = dual_halves(first, MESSAGE);
    let (second_bls, _) = dual_halves(second, MESSAGE);
    let signatures = BTreeMap::from([
        (SIGNERS[0], Sig::Dual(first_bls, shared.clone())),
        (SIGNERS[1], Sig::Dual(second_bls, shared)),
    ]);
    let mut registered = registered_pairs(&validators);
    registered[SIGNERS[1]] = Some(ConsensusPubKey::SlhDsa(HybridPubKey::new(
        slh_dsa_key(first),
        ed448_key(second),
    )));
    assert_ne!(registered[SIGNERS[0]], registered[SIGNERS[1]]);
    for (&index, signature) in &signatures {
        let key = registered[index].as_ref().unwrap();
        let valid = bls_form(&validators[index]).validate_dual(key, signature, MESSAGE);
        assert!(valid, "signer {index}");
    }
    let qc = ConsensusPubKey::assemble(&params, &signatures).unwrap();

    let result = ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// Checks that `value` encodes to the bytes `bare` encodes to, in every wire encoding.
fn assert_encodes_like<T: Serialize, B: Serialize>(value: &T, bare: &B) {
    assert_eq!(
        bincode::serialize(value).unwrap(),
        bincode::serialize(bare).unwrap(),
        "bincode"
    );
    assert_eq!(
        bincode_opts().serialize(value).unwrap(),
        bincode_opts().serialize(bare).unwrap(),
        "bincode_opts"
    );
    assert_eq!(
        serde_json::to_string(value).unwrap(),
        serde_json::to_string(bare).unwrap(),
        "JSON"
    );
}

/// Checks that what `encoded` encodes to decodes as `expected`, in every wire encoding.
fn assert_decodes_as<E, T>(encoded: &E, expected: &T)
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

fn assert_round_trips<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    assert_decodes_as(value, value);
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

/// The hybrid certificate of `MESSAGE` by the `SIGNERS`, assembled by the bare hybrid type.
fn hybrid_certificate(validators: &[ConsensusPrivKey]) -> HybridQc {
    let entries = table(validators, pair_key);
    HybridQc::assemble(
        &HybridQcParams {
            entries: &entries,
            threshold: U256::from(THRESHOLD),
        },
        &hybrid_signatures(validators, &SIGNERS),
    )
    .unwrap()
}

/// The certificate of the bare SLH-DSA signatures of `MESSAGE` by the `SIGNERS`, under their bare
/// SLH-DSA keys.
fn bare_slh_dsa_certificate(validators: &[ConsensusPrivKey]) -> SlhDsaQc {
    let entries = table(validators, slh_dsa_key);
    let signatures = SIGNERS
        .iter()
        .map(|&index| (index, dual_halves(&validators[index], MESSAGE).1))
        .collect();
    SlhDsaQc::assemble(
        &CertificateParams {
            entries: &entries,
            threshold: U256::from(THRESHOLD),
        },
        &signatures,
    )
    .unwrap()
}

/// The hybrid signatures of `MESSAGE` by `signers`, each under its index.
fn hybrid_signatures(
    validators: &[ConsensusPrivKey],
    signers: &[usize],
) -> BTreeMap<usize, HybridSignature> {
    signers
        .iter()
        .map(|&index| (index, hybrid_signature(&validators[index], MESSAGE)))
        .collect()
}

fn consensus_signatures(
    signatures: BTreeMap<usize, HybridSignature>,
) -> BTreeMap<usize, ConsensusSignature> {
    signatures
        .into_iter()
        .map(|(index, signature)| (index, Sig::SlhDsa(signature)))
        .collect()
}

/// The dual signatures of `MESSAGE` by `signers`, each under its index.
fn dual_signatures(
    validators: &[ConsensusPrivKey],
    signers: &[usize],
) -> BTreeMap<usize, ConsensusSignature> {
    signers
        .iter()
        .map(|&index| {
            let signature = ConsensusPubKey::sign_dual(&validators[index], MESSAGE).unwrap();
            (index, signature)
        })
        .collect()
}

/// The pair registered for each validator of the table: its own.
fn registered_pairs(validators: &[ConsensusPrivKey]) -> Vec<Option<ConsensusPubKey>> {
    validators
        .iter()
        .map(|validator| Some(pair_form(validator)))
        .collect()
}

/// The BLS and the bare SLH-DSA signature of `message` by `validator`, the halves of a dual vote.
fn dual_halves(validator: &ConsensusPrivKey, message: &[u8]) -> (BLSSignature, SlhDsaSignature) {
    let Sig::Bls(bls) = bls_signature(validator, message) else {
        panic!("a BLS key signs in the BLS form");
    };
    let slh_dsa = validator.slh_dsa().unwrap().sign(message).unwrap();
    (bls, slh_dsa)
}

fn bls_signature(validator: &ConsensusPrivKey, message: &[u8]) -> ConsensusSignature {
    BLSPubKey::sign(validator, message, SchemeId::Bls).unwrap()
}

/// The hybrid signature of `message` by the SLH-DSA and Ed448 secrets of `validator`, made by the
/// bare hybrid key.
fn hybrid_signature(validator: &ConsensusPrivKey, message: &[u8]) -> HybridSignature {
    HybridPrivKey::new(
        validator.slh_dsa().unwrap().clone(),
        validator.ed448().unwrap().clone(),
    )
    .sign(message)
    .unwrap()
}

fn params(entries: &[Entry], threshold: u8) -> QcParams<'_, ConsensusPubKey, ()> {
    ConsensusPubKey::public_parameter(entries, U256::from(threshold))
}

fn pair_table(validators: &[ConsensusPrivKey]) -> Vec<Entry> {
    table(validators, pair_form)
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
    ConsensusPubKey::Bls(bls_key(validator))
}

fn pair_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::SlhDsa(pair_key(validator))
}

/// The pair of the public keys of `validator`'s SLH-DSA and Ed448 secrets.
fn pair_key(validator: &ConsensusPrivKey) -> HybridPubKey {
    HybridPubKey::new(slh_dsa_key(validator), ed448_key(validator))
}

fn bls_key(validator: &ConsensusPrivKey) -> BLSPubKey {
    BLSPubKey::from(validator.bls())
}

fn slh_dsa_key(validator: &ConsensusPrivKey) -> SlhDsaPubKey {
    validator.slh_dsa().unwrap().public_key()
}

fn ed448_key(validator: &ConsensusPrivKey) -> Ed448PubKey {
    validator.ed448().unwrap().public_key()
}

/// The validators of the stake tables, one for each of `STAKES`.
fn validators() -> Vec<ConsensusPrivKey> {
    (0..STAKES.len()).map(validator).collect()
}

/// A private key with all three secrets: the BLS secret of `generated_from_seed_indexed`, and a
/// seeded SLH-DSA secret and Ed448 secret.
fn validator(index: usize) -> ConsensusPrivKey {
    slh_dsa_only(index).with_ed448(Some(ed448_secret(index)))
}

/// The keys of validator `index` that lack the SLH-DSA secret, the Ed448 secret, or both.
fn partial_keys(index: usize) -> [(&'static str, ConsensusPrivKey); 3] {
    [
        ("SLH-DSA secret only", slh_dsa_only(index)),
        (
            "Ed448 secret only",
            ConsensusPrivKey::from(bls_secret(index)).with_ed448(Some(ed448_secret(index))),
        ),
        ("BLS secret only", ConsensusPrivKey::from(bls_secret(index))),
    ]
}

/// The key of validator `index` with its BLS and SLH-DSA secrets, and no Ed448 secret.
fn slh_dsa_only(index: usize) -> ConsensusPrivKey {
    ConsensusPrivKey::new(bls_secret(index), Some(slh_dsa_secret(index)))
}

fn bls_secret(index: usize) -> BLSPrivKey {
    BLSPubKey::generated_from_seed_indexed([0; 32], index as u64)
        .1
        .bls()
        .clone()
}

fn slh_dsa_secret(index: usize) -> SlhDsaPrivKey {
    SlhDsaPrivKey::from_seed(&[index as u8 + 1; 48]).unwrap()
}

/// The Ed448 secret of 57 bytes `index + 1`. Any 57 bytes are an Ed448 secret.
fn ed448_secret(index: usize) -> Ed448PrivKey {
    Ed448PrivKey::try_from(&[index as u8 + 1; Ed448PrivKey::LEN][..]).unwrap()
}
