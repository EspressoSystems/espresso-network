//! Signing, verifying, assembling and checking the dual forms: a vote for an upgrade to the
//! signing version carries a BLS and a hybrid (SLH-DSA and Ed448) signature, and its certificate
//! is checked against a BLS stake table and the SLH-DSA and Ed448 key pair registered for each
//! signer.
//!
//! Only the dual methods accept a dual value. The plain methods reject one, so a dual signature
//! or certificate never counts without its registered keys. A bare `BLSPubKey` has no dual form.

use std::collections::BTreeMap;

use alloy_primitives::U256;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    ed448::Ed448PrivKey,
    hybrid::{HybridPubKey, HybridQc, HybridQcParams, HybridSignature},
    qc::QcParams,
    signature_key::{BLSPubKey, BLSSignature},
    slh_dsa::{SlhDsaPrivKey, SlhDsaPubKey},
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
};

type Entry = StakeTableEntry<ConsensusPubKey>;
type Sig = ConsensusSignature;
type Qc = ConsensusQc;

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"dual signing test message, 32 B!";
const OTHER_MESSAGE: &[u8; 32] = &[8; 32];
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;
/// Not in the stake table, and holds keys of its own.
const OUTSIDER: usize = 7;

// sign_dual

#[test]
fn sign_dual_signs_with_the_bls_and_the_slh_dsa_secret() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();
    let Sig::Dual(bls, hybrid) = &signature else {
        panic!("not the dual form: {signature:?}");
    };
    assert!(bls_key(&own).validate(&Sig::Bls(bls.clone()), MESSAGE));
    pair_key(&own).verify(MESSAGE, hybrid).unwrap();
}

#[test]
fn sign_dual_without_an_slh_dsa_secret_fails() {
    let bls_only = ConsensusPrivKey::from(validator(0).bls().clone());

    let result = ConsensusPubKey::sign_dual(&bls_only, MESSAGE);
    assert!(result.is_err(), "{result:?}");
}

// validate_dual

#[test]
fn validate_dual_accepts_a_dual_signature_under_the_bls_key_and_the_registered_key() {
    let own = validator(0);

    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &dual_signature(&own), MESSAGE));
}

/// The signature of [`ConsensusPubKey::sign_dual`] validates, as one made of its two halves does.
#[test]
fn validate_dual_accepts_the_signature_of_sign_dual() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign_dual(&own, MESSAGE).unwrap();
    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));
}

#[test]
fn validate_dual_rejects_another_validators_registered_key() {
    let own = validator(0);
    let signature = dual_signature(&own);
    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));

    let registered = slh_dsa_form(&validator(1));
    assert!(!bls_form(&own).validate_dual(&registered, &signature, MESSAGE));
}

/// Also the validator's own BLS key in the place of its SLH-DSA key.
#[test]
fn validate_dual_rejects_a_bls_key_as_the_registered_key() {
    let own = validator(0);
    let signature = dual_signature(&own);
    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));

    for registered in [bls_form(&own), bls_form(&validator(1))] {
        assert!(
            !bls_form(&own).validate_dual(&registered, &signature, MESSAGE),
            "{registered}"
        );
    }
}

#[test]
fn validate_dual_rejects_swapped_keys() {
    let own = validator(0);
    let signature = dual_signature(&own);
    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));

    assert!(!slh_dsa_form(&own).validate_dual(&bls_form(&own), &signature, MESSAGE));
}

#[test]
fn validate_dual_rejects_other_data() {
    let own = validator(0);
    let signature = dual_signature_of(&own, &own, &own, OTHER_MESSAGE);
    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, OTHER_MESSAGE));

    assert!(!bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));
}

/// A plain signature of either scheme by the validator's own secrets: a BLS signature, or the
/// hybrid signature of the SLH-DSA form.
#[test]
fn validate_dual_rejects_a_plain_signature() {
    let own = validator(0);
    let (bls, _) = halves(&own, MESSAGE);
    let hybrid = own.hybrid().unwrap().sign(MESSAGE).unwrap();
    assert!(bls_key(&own).validate(&Sig::Bls(bls.clone()), MESSAGE));
    pair_key(&own).verify(MESSAGE, &hybrid).unwrap();

    for signature in [Sig::Bls(bls), Sig::Hybrid(hybrid)] {
        assert!(
            !bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE),
            "{signature:?}"
        );
    }
}

#[test]
fn validate_dual_rejects_a_bls_half_of_another_key() {
    let own = validator(0);
    let signature = dual_signature_of(&validator(1), &own, &own, MESSAGE);

    assert!(!bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));
}

/// The BLS and Ed448 halves are the signer's.
#[test]
fn validate_dual_rejects_an_slh_dsa_half_of_another_key() {
    let own = validator(0);
    let signature = dual_signature_of(&own, &validator(1), &own, MESSAGE);

    assert!(!bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));
}

/// `validate` accepts no dual signature, with either of the signer's keys.
#[test]
fn validate_rejects_a_dual_signature() {
    let own = validator(0);
    let signature = dual_signature(&own);
    assert!(bls_form(&own).validate_dual(&slh_dsa_form(&own), &signature, MESSAGE));

    for key in [bls_form(&own), slh_dsa_form(&own)] {
        assert!(!key.validate(&signature, MESSAGE), "{key}");
    }
}

// assemble

/// The bits are the map's indices, the aggregate is the one the BLS halves assemble into, and the
/// hybrid signatures are the halves in index order.
#[test]
fn bls_table_assembles_dual_signatures_into_a_dual_certificate() {
    let validators = validators();
    let entries = bls_table(&validators);
    let signatures = dual_signatures(&validators, &SIGNERS);

    let qc = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures).unwrap();
    let Qc::Dual(aggregate, certificate) = &qc else {
        panic!("not the dual form: {qc:?}");
    };
    assert_eq!(certificate.signers(), bits_of(&SIGNERS).as_bitslice());
    assert_eq!(qc.signer_bits(), bits_of(&SIGNERS).as_bitslice());
    assert_eq!(*aggregate, bls_aggregate(&validators, &SIGNERS));
    assert_eq!(certificate.slh_dsa().signatures().len(), SIGNERS.len());
    assert_eq!(certificate.ed448_signatures().len(), SIGNERS.len());
    let hybrid_signatures = certificate
        .slh_dsa()
        .signatures()
        .iter()
        .zip(certificate.ed448_signatures())
        .map(|(slh_dsa, ed448)| HybridSignature::new(slh_dsa.clone(), ed448.clone()));
    for (&index, signature) in SIGNERS.iter().zip(hybrid_signatures) {
        let Sig::Dual(_, expected) = &signatures[&index] else {
            unreachable!()
        };
        assert_eq!(&signature, expected, "signer {index}");
        pair_key(&validators[index])
            .verify(MESSAGE, &signature)
            .unwrap_or_else(|err| panic!("signer {index}: {err}"));
    }
}

#[test]
fn bls_table_assemble_rejects_dual_signatures_below_the_threshold() {
    let validators = validators();
    let entries = bls_table(&validators);
    let signatures = dual_signatures(&validators, &SIGNERS[..1]);
    let stake = STAKES[SIGNERS[0]];
    assert!(ConsensusPubKey::assemble(&params(&entries, stake), &signatures).is_ok());

    let result = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_table_assemble_rejects_a_dual_signature_outside_the_table() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = dual_signatures(&validators, &SIGNERS);
    assert!(ConsensusPubKey::assemble(&params, &signatures).is_ok());

    signatures.insert(entries.len(), dual_signature(&validator(OUTSIDER)));
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

/// One signer's signature is a plain BLS signature, the other's a dual one.
#[test]
fn bls_table_assemble_rejects_plain_and_dual_signatures_mixed() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = dual_signatures(&validators, &SIGNERS);
    assert!(ConsensusPubKey::assemble(&params, &signatures).is_ok());

    let (bls, _) = halves(&validators[SIGNERS[1]], MESSAGE);
    signatures.insert(SIGNERS[1], Sig::Bls(bls));
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_assemble_rejects_dual_signatures() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let signatures = dual_signatures(&validators, &SIGNERS);

    let result = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures);
    assert!(result.is_err(), "{result:?}");
}

// check

/// `check` accepts no dual certificate, against a table of either form.
#[test]
fn check_rejects_a_dual_certificate() {
    let validators = validators();
    let bls_entries = bls_table(&validators);
    let qc = dual_certificate(&validators);
    ConsensusPubKey::check_dual(
        &params(&bls_entries, THRESHOLD),
        &registered_keys(&validators),
        MESSAGE,
        &qc,
    )
    .unwrap();

    for entries in [bls_entries, slh_dsa_table(&validators)] {
        let result = ConsensusPubKey::check(&params(&entries, THRESHOLD), MESSAGE, &qc);
        assert!(result.is_err(), "{:?}: {result:?}", entries[0].stake_key);
    }
}

// check_dual

#[test]
fn check_dual_accepts_a_dual_certificate_against_the_registered_keys() {
    let validators = validators();
    let entries = bls_table(&validators);

    ConsensusPubKey::check_dual(
        &params(&entries, THRESHOLD),
        &registered_keys(&validators),
        MESSAGE,
        &dual_certificate(&validators),
    )
    .unwrap();
}

/// The certificate's own assembly checks too.
#[test]
fn check_dual_accepts_the_certificate_assemble_gives() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = ConsensusPubKey::assemble(&params, &dual_signatures(&validators, &SIGNERS)).unwrap();

    ConsensusPubKey::check_dual(&params, &registered_keys(&validators), MESSAGE, &qc).unwrap();
}

/// Only signers need a registered key.
#[test]
fn check_dual_accepts_non_signers_without_a_registered_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let mut registered = registered_keys(&validators);
    for (index, key) in registered.iter_mut().enumerate() {
        if !SIGNERS.contains(&index) {
            *key = None;
        }
    }

    ConsensusPubKey::check_dual(
        &params(&entries, THRESHOLD),
        &registered,
        MESSAGE,
        &dual_certificate(&validators),
    )
    .unwrap();
}

#[test]
fn check_dual_rejects_other_data() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let registered = registered_keys(&validators);
    let qc = dual_certificate(&validators);
    ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc).unwrap();

    let result = ConsensusPubKey::check_dual(&params, &registered, OTHER_MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn check_dual_rejects_stake_below_the_threshold() {
    let validators = validators();
    let entries = bls_table(&validators);
    let registered = registered_keys(&validators);
    let qc = dual_certificate(&validators);
    ConsensusPubKey::check_dual(&params(&entries, THRESHOLD), &registered, MESSAGE, &qc).unwrap();

    let result =
        ConsensusPubKey::check_dual(&params(&entries, THRESHOLD + 1), &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn check_dual_rejects_a_signer_without_a_registered_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let qc = dual_certificate(&validators);
    let mut registered = registered_keys(&validators);
    registered[SIGNERS[1]] = None;

    let result =
        ConsensusPubKey::check_dual(&params(&entries, THRESHOLD), &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// Also the signer's own BLS key.
#[test]
fn check_dual_rejects_a_bls_key_registered_for_a_signer() {
    let validators = validators();
    let entries = bls_table(&validators);
    let qc = dual_certificate(&validators);
    let mut registered = registered_keys(&validators);
    registered[SIGNERS[1]] = Some(bls_form(&validators[SIGNERS[1]]));

    let result =
        ConsensusPubKey::check_dual(&params(&entries, THRESHOLD), &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The key registered for a signer is not the one that made its hybrid signature.
#[test]
fn check_dual_rejects_a_signer_registered_with_another_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let qc = dual_certificate(&validators);
    let mut registered = registered_keys(&validators);
    registered[SIGNERS[1]] = Some(slh_dsa_form(&validator(OUTSIDER)));

    let result =
        ConsensusPubKey::check_dual(&params(&entries, THRESHOLD), &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The second signer's record names the first signer's key pair, and its vote copies the first
/// signer's hybrid half. Each signature verifies, but one SLH-DSA key must not count twice.
#[test]
fn check_dual_rejects_two_signers_with_the_same_registered_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let [first, second] = SIGNERS.map(|index| &validators[index]);
    let (first_bls, shared) = halves(first, MESSAGE);
    let signatures = BTreeMap::from([
        (SIGNERS[0], Sig::Dual(first_bls, shared.clone())),
        (SIGNERS[1], Sig::Dual(halves(second, MESSAGE).0, shared)),
    ]);
    let mut registered = registered_keys(&validators);
    registered[SIGNERS[1]] = Some(slh_dsa_form(first));
    for (&index, signature) in &signatures {
        let key = registered[index].as_ref().unwrap();
        let valid = bls_form(&validators[index]).validate_dual(key, signature, MESSAGE);
        assert!(valid, "signer {index}");
    }
    let qc = ConsensusPubKey::assemble(&params, &signatures).unwrap();

    let result = ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// Every non-signer is registered with the first signer's key, so non-signers share it with a
/// signer and with each other. Only signers count.
#[test]
fn check_dual_accepts_non_signers_sharing_a_signers_registered_key() {
    let validators = validators();
    let entries = bls_table(&validators);
    let mut registered = registered_keys(&validators);
    for (index, key) in registered.iter_mut().enumerate() {
        if !SIGNERS.contains(&index) {
            *key = Some(slh_dsa_form(&validators[SIGNERS[0]]));
        }
    }

    ConsensusPubKey::check_dual(
        &params(&entries, THRESHOLD),
        &registered,
        MESSAGE,
        &dual_certificate(&validators),
    )
    .unwrap();
}

#[test]
fn check_dual_rejects_registered_keys_of_another_length() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = dual_certificate(&validators);
    let registered = registered_keys(&validators);
    let mut longer = registered.clone();
    longer.push(Some(slh_dsa_form(&validator(OUTSIDER))));

    for registered in [&registered[..registered.len() - 1], &longer[..]] {
        let result = ConsensusPubKey::check_dual(&params, registered, MESSAGE, &qc);
        assert!(result.is_err(), "{} keys: {result:?}", registered.len());
    }
}

/// The certificate is assembled over the table and the outsider after it, and the outsider signs:
/// it has a bit past the end of the table.
#[test]
fn check_dual_rejects_more_signer_bits_than_entries() {
    let validators = validators();
    let entries = bls_table(&validators);
    let registered = registered_keys(&validators);
    let outsider = validator(OUTSIDER);
    let longer = bls_table_and_outsider(&validators);
    let longer_params = params(&longer, THRESHOLD);
    let mut longer_registered = registered.clone();
    longer_registered.push(Some(slh_dsa_form(&outsider)));
    let mut signatures = dual_signatures(&validators, &SIGNERS);
    signatures.insert(entries.len(), dual_signature(&outsider));
    let qc = ConsensusPubKey::assemble(&longer_params, &signatures).unwrap();
    ConsensusPubKey::check_dual(&longer_params, &longer_registered, MESSAGE, &qc).unwrap();
    assert!(qc.signer_bits()[entries.len()]);

    let result =
        ConsensusPubKey::check_dual(&params(&entries, THRESHOLD), &registered, MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

/// The certificate is assembled over the table without its last entry, which does not sign.
#[test]
fn check_dual_rejects_fewer_signer_bits_than_entries() {
    let validators = validators();
    let entries = bls_table(&validators);
    let shorter = &validators[..validators.len() - 1];
    let shorter_entries = bls_table(shorter);
    let shorter_params = params(&shorter_entries, THRESHOLD);
    let qc =
        ConsensusPubKey::assemble(&shorter_params, &dual_signatures(shorter, &SIGNERS)).unwrap();
    ConsensusPubKey::check_dual(&shorter_params, &registered_keys(shorter), MESSAGE, &qc).unwrap();
    assert_eq!(qc.signer_bits().len(), entries.len() - 1);

    let result = ConsensusPubKey::check_dual(
        &params(&entries, THRESHOLD),
        &registered_keys(&validators),
        MESSAGE,
        &qc,
    );
    assert!(result.is_err(), "{result:?}");
}

/// A plain certificate of either scheme by the same signers: a BLS certificate, or the hybrid
/// certificate of the SLH-DSA form.
#[test]
fn check_dual_rejects_a_plain_certificate() {
    let validators = validators();
    let entries = bls_table(&validators);
    let Qc::Dual(aggregate, certificate) = dual_certificate(&validators) else {
        unreachable!()
    };
    let bls = Qc::Bls(aggregate, certificate.signers().to_bitvec());
    ConsensusPubKey::check(&params(&entries, THRESHOLD), MESSAGE, &bls).unwrap();
    let hybrid = hybrid_certificate(&validators);
    assert_eq!(hybrid.signers(), certificate.signers());

    for qc in [bls, Qc::Hybrid(hybrid)] {
        let result = ConsensusPubKey::check_dual(
            &params(&entries, THRESHOLD),
            &registered_keys(&validators),
            MESSAGE,
            &qc,
        );
        assert!(result.is_err(), "{qc:?}: {result:?}");
    }
}

#[test]
fn check_dual_rejects_an_slh_dsa_table() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);

    let result = ConsensusPubKey::check_dual(
        &params(&entries, THRESHOLD),
        &registered_keys(&validators),
        MESSAGE,
        &dual_certificate(&validators),
    );
    assert!(result.is_err(), "{result:?}");
}

// signers

#[test]
fn signers_of_a_dual_certificate_are_the_bls_keys_at_its_bits() {
    let validators = validators();
    let entries = bls_table(&validators);

    let signers =
        ConsensusPubKey::signers(&params(&entries, THRESHOLD), &dual_certificate(&validators))
            .unwrap();
    assert_eq!(signers, SIGNERS.map(|index| bls_form(&validators[index])));
}

// A bare BLS key has no dual form.

#[test]
fn bls_key_sign_dual_fails_also_with_an_slh_dsa_secret() {
    let own = validator(0);
    let bls_only = ConsensusPrivKey::from(own.bls().clone());

    for private_key in [&own, &bls_only] {
        let result = BLSPubKey::sign_dual(private_key, MESSAGE);
        assert!(result.is_err(), "{result:?}");
    }
}

#[test]
fn bls_key_validate_dual_is_false() {
    let own = validator(0);

    assert!(!bls_key(&own).validate_dual(&bls_key(&own), &dual_signature(&own), MESSAGE));
}

#[test]
fn bls_key_validate_rejects_a_dual_signature() {
    let own = validator(0);

    assert!(!bls_key(&own).validate(&dual_signature(&own), MESSAGE));
}

#[test]
fn bls_key_assemble_rejects_dual_signatures() {
    let validators = validators();
    let entries = bare_bls_table(&validators);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));

    let result = BLSPubKey::assemble(&params, &dual_signatures(&validators, &SIGNERS));
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_key_check_rejects_a_dual_certificate() {
    let validators = validators();
    let entries = bare_bls_table(&validators);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));

    let result = BLSPubKey::check(&params, MESSAGE, &dual_certificate(&validators));
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_key_check_dual_fails() {
    let validators = validators();
    let entries = bare_bls_table(&validators);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let registered: Vec<_> = validators
        .iter()
        .map(|validator| Some(bls_key(validator)))
        .collect();

    let result = BLSPubKey::check_dual(
        &params,
        &registered,
        MESSAGE,
        &dual_certificate(&validators),
    );
    assert!(result.is_err(), "{result:?}");
}

/// The dual certificate of `MESSAGE` by the `SIGNERS`, made of the aggregate the bare BLS key
/// assembles and the certificate the bare hybrid type assembles over the validators' pairs.
fn dual_certificate(validators: &[ConsensusPrivKey]) -> ConsensusQc {
    ConsensusQc::Dual(
        bls_aggregate(validators, &SIGNERS),
        hybrid_certificate(validators),
    )
}

/// The hybrid certificate of `MESSAGE` by the `SIGNERS`, assembled by the bare hybrid type over
/// the validators' pairs.
fn hybrid_certificate(validators: &[ConsensusPrivKey]) -> HybridQc {
    let entries = table(validators, pair_key);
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

/// The aggregate of the BLS signatures of `MESSAGE` by `signers`, assembled by the bare BLS key.
fn bls_aggregate(validators: &[ConsensusPrivKey], signers: &[usize]) -> BLSSignature {
    let entries = bare_bls_table(validators);
    let params = BLSPubKey::public_parameter(&entries, U256::ZERO);
    let signatures = signers
        .iter()
        .map(|&index| (index, Sig::Bls(halves(&validators[index], MESSAGE).0)))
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

/// The key registered for each validator of the table: its own pair of an SLH-DSA and an Ed448
/// key.
fn registered_keys(validators: &[ConsensusPrivKey]) -> Vec<Option<ConsensusPubKey>> {
    validators
        .iter()
        .map(|validator| Some(slh_dsa_form(validator)))
        .collect()
}

fn dual_signature(validator: &ConsensusPrivKey) -> ConsensusSignature {
    dual_signature_of(validator, validator, validator, MESSAGE)
}

/// The dual signature of `message` whose BLS half `bls_signer` makes, and whose hybrid half holds
/// the SLH-DSA signature `slh_dsa_signer` makes and the Ed448 signature `ed448_signer` makes, each
/// with its bare key.
fn dual_signature_of(
    bls_signer: &ConsensusPrivKey,
    slh_dsa_signer: &ConsensusPrivKey,
    ed448_signer: &ConsensusPrivKey,
    message: &[u8],
) -> ConsensusSignature {
    let hybrid = HybridSignature::new(
        halves(slh_dsa_signer, message).1.slh_dsa().clone(),
        halves(ed448_signer, message).1.ed448().clone(),
    );
    Sig::Dual(halves(bls_signer, message).0, hybrid)
}

/// The BLS and the hybrid signature of `message` by `validator`, each made by its bare key.
fn halves(validator: &ConsensusPrivKey, message: &[u8]) -> (BLSSignature, HybridSignature) {
    let Sig::Bls(bls) = BLSPubKey::sign(validator, message, SchemeId::Bls).unwrap() else {
        panic!("a BLS key signs in the BLS form");
    };
    let hybrid = validator.hybrid().unwrap().sign(message).unwrap();
    (bls, hybrid)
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

/// The BLS table of `validators` with one entry more after it: the outsider's, with a stake of one.
fn bls_table_and_outsider(validators: &[ConsensusPrivKey]) -> Vec<Entry> {
    let mut entries = bls_table(validators);
    entries.push(StakeTableEntry {
        stake_key: bls_form(&validator(OUTSIDER)),
        stake_amount: U256::from(1),
    });
    entries
}

fn slh_dsa_table(validators: &[ConsensusPrivKey]) -> Vec<Entry> {
    table(validators, slh_dsa_form)
}

fn bare_bls_table(validators: &[ConsensusPrivKey]) -> Vec<StakeTableEntry<BLSPubKey>> {
    table(validators, bls_key)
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

fn slh_dsa_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::Hybrid(pair_key(validator))
}

/// The pair of the public keys of `validator`'s SLH-DSA and Ed448 secrets.
fn pair_key(validator: &ConsensusPrivKey) -> HybridPubKey {
    HybridPubKey::new(
        slh_dsa_key(validator),
        validator.ed448().unwrap().public_key(),
    )
}

fn bls_key(validator: &ConsensusPrivKey) -> BLSPubKey {
    BLSPubKey::from(validator.bls())
}

fn slh_dsa_key(validator: &ConsensusPrivKey) -> SlhDsaPubKey {
    validator.slh_dsa().unwrap().public_key()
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
