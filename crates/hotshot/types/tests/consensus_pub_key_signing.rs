//! `ConsensusPubKey` as a `SignatureKey`. Its BLS form signs, verifies and assembles exactly as a
//! bare `BLSPubKey` does. Its SLH-DSA form, the pair of an SLH-DSA and an Ed448 key, does the same
//! with hybrid signatures and certificates.
//! A key verifies only signatures and certificates of its own form, and a stake table of both
//! forms neither assembles nor checks a certificate.

use std::collections::BTreeMap;

use alloy_primitives::U256;
use bitvec::vec::BitVec;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    ed448::Ed448PrivKey,
    hybrid::{HybridPubKey, HybridQc, HybridQcParams, HybridSignature},
    qc::QcParams,
    signature_key::BLSPubKey,
    slh_dsa::SlhDsaPrivKey,
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
};

type Entry = StakeTableEntry<ConsensusPubKey>;

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"consensus pub key test message!!";
const OTHER_MESSAGE: &[u8; 32] = &[8; 32];
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;

#[test]
fn seeded_key_is_the_bls_form_of_the_bare_seeded_key() {
    for (seed, index) in [([0; 32], 0), ([0; 32], 3), ([42; 32], 9)] {
        let (bare, bare_private_key) = BLSPubKey::generated_from_seed_indexed(seed, index);

        let (key, private_key) = ConsensusPubKey::generated_from_seed_indexed(seed, index);
        assert_eq!(key, ConsensusPubKey::Bls(bare), "{index}");
        assert_eq!(private_key, bare_private_key, "{index}");
        assert_eq!(private_key.slh_dsa(), None, "{index}");
    }
}

#[test]
fn genesis_proposer_is_the_bls_form_of_the_bare_genesis_proposer() {
    assert_eq!(
        ConsensusPubKey::genesis_proposer_pk(),
        ConsensusPubKey::Bls(BLSPubKey::genesis_proposer_pk())
    );
}

#[test]
fn verification_key_is_the_key_itself() {
    let own = validator(0);

    for key in [bls_form(&own), slh_dsa_form(&own)] {
        assert_eq!(key.to_verification_key(), key);
    }
}

#[test]
fn from_private_is_the_bls_form_also_with_an_slh_dsa_secret() {
    let own = validator(0);
    let bls_only = ConsensusPrivKey::from(own.bls().clone());

    for private_key in [&own, &bls_only] {
        assert_eq!(ConsensusPubKey::from_private(private_key), bls_form(&own));
    }
}

#[test]
fn from_private_for_bls_is_the_bls_form() {
    let own = validator(0);
    let bls_only = ConsensusPrivKey::from(own.bls().clone());

    for private_key in [&own, &bls_only] {
        assert_eq!(
            ConsensusPubKey::from_private_for(private_key, SchemeId::Bls),
            Some(bls_form(&own))
        );
    }
}

#[test]
fn from_private_for_slh_dsa_is_the_slh_dsa_form_of_the_slh_dsa_secret() {
    let own = validator(0);

    assert_eq!(
        ConsensusPubKey::from_private_for(&own, SchemeId::SlhDsa),
        Some(slh_dsa_form(&own))
    );
}

#[test]
fn from_private_for_slh_dsa_without_an_slh_dsa_secret_is_none() {
    let bls_only = ConsensusPrivKey::from(validator(0).bls().clone());

    assert_eq!(
        ConsensusPubKey::from_private_for(&bls_only, SchemeId::SlhDsa),
        None
    );
}

#[test]
fn scheme_is_the_form_of_the_key() {
    let own = validator(0);

    assert_eq!(bls_form(&own).scheme(), SchemeId::Bls);
    assert_eq!(slh_dsa_form(&own).scheme(), SchemeId::SlhDsa);
}

/// BLS signing is deterministic, so the signature is the one the bare key makes.
#[test]
fn sign_with_bls_is_the_bare_bls_signature() {
    let own = validator(0);
    let bls_only = ConsensusPrivKey::from(own.bls().clone());

    for private_key in [&own, &bls_only] {
        let expected = BLSPubKey::sign(private_key, MESSAGE, SchemeId::Bls).unwrap();

        let signature = ConsensusPubKey::sign(private_key, MESSAGE, SchemeId::Bls).unwrap();
        assert_eq!(signature, expected);
    }
}

#[test]
fn sign_with_slh_dsa_makes_a_signature_the_slh_dsa_key_verifies() {
    let own = validator(0);

    let signature = ConsensusPubKey::sign(&own, MESSAGE, SchemeId::SlhDsa).unwrap();
    let ConsensusSignature::SlhDsa(bare) = &signature else {
        panic!("not the SLH-DSA form: {signature:?}");
    };
    slh_dsa_key(&own).verify(MESSAGE, bare).unwrap();
}

#[test]
fn sign_with_slh_dsa_without_an_slh_dsa_secret_fails() {
    let bls_only = ConsensusPrivKey::from(validator(0).bls().clone());

    let result = ConsensusPubKey::sign(&bls_only, MESSAGE, SchemeId::SlhDsa);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_form_accepts_its_own_bls_signature() {
    let own = validator(0);

    assert!(bls_form(&own).validate(&bls_signature(&own, MESSAGE), MESSAGE));
}

#[test]
fn bls_form_rejects_a_bls_signature_of_other_data() {
    let own = validator(0);
    let signature = bls_signature(&own, OTHER_MESSAGE);
    assert!(bls_key(&own).validate(&signature, OTHER_MESSAGE));

    assert!(!bls_form(&own).validate(&signature, MESSAGE));
}

#[test]
fn bls_form_rejects_another_keys_bls_signature() {
    let own = validator(0);
    let other = validator(1);
    let signature = bls_signature(&other, MESSAGE);
    assert!(bls_key(&other).validate(&signature, MESSAGE));

    assert!(!bls_form(&own).validate(&signature, MESSAGE));
}

/// Also the hybrid signature by the secrets beside the key's own BLS secret.
#[test]
fn bls_form_rejects_every_slh_dsa_signature() {
    let own = validator(0);
    let other = validator(1);

    let signatures = [&own, &other].map(|signer| {
        let signature = signer.hybrid().unwrap().sign(MESSAGE).unwrap();
        slh_dsa_key(signer).verify(MESSAGE, &signature).unwrap();
        ConsensusSignature::SlhDsa(signature)
    });

    for signature in &signatures {
        assert!(!bls_form(&own).validate(signature, MESSAGE));
    }
}

#[test]
fn slh_dsa_form_accepts_its_own_slh_dsa_signature() {
    let own = validator(0);

    let signature = slh_dsa_signature(&own, MESSAGE);
    assert!(slh_dsa_form(&own).validate(&signature, MESSAGE));
}

#[test]
fn slh_dsa_form_rejects_a_signature_of_other_data() {
    let own = validator(0);
    let signature = own.hybrid().unwrap().sign(OTHER_MESSAGE).unwrap();
    slh_dsa_key(&own).verify(OTHER_MESSAGE, &signature).unwrap();

    let signature = ConsensusSignature::SlhDsa(signature);
    assert!(!slh_dsa_form(&own).validate(&signature, MESSAGE));
}

#[test]
fn slh_dsa_form_rejects_another_keys_signature() {
    let own = validator(0);
    let other = validator(1);
    let signature = other.hybrid().unwrap().sign(MESSAGE).unwrap();
    slh_dsa_key(&other).verify(MESSAGE, &signature).unwrap();

    let signature = ConsensusSignature::SlhDsa(signature);
    assert!(!slh_dsa_form(&own).validate(&signature, MESSAGE));
}

/// Also the BLS signature by the secret beside the key's own SLH-DSA and Ed448 secrets.
#[test]
fn slh_dsa_form_rejects_every_bls_signature() {
    let own = validator(0);
    let other = validator(1);

    let signatures = [&own, &other].map(|signer| {
        let signature = bls_signature(signer, MESSAGE);
        assert!(bls_key(signer).validate(&signature, MESSAGE));
        signature
    });

    for signature in &signatures {
        assert!(!slh_dsa_form(&own).validate(signature, MESSAGE));
    }
}

#[test]
fn stake_table_entry_holds_the_key_and_its_stake() {
    let own = validator(0);
    let stake = U256::from(17);

    for key in [bls_form(&own), slh_dsa_form(&own)] {
        let entry = key.stake_table_entry(stake);
        assert_eq!(entry.stake_key, key);
        assert_eq!(entry.stake_amount, stake);
        assert_eq!(ConsensusPubKey::public_key(&entry), key);
    }
}

#[test]
fn public_parameter_holds_the_entries_and_the_threshold() {
    let validators = validators();
    let threshold = U256::from(THRESHOLD);

    for entries in [bls_table(&validators), slh_dsa_table(&validators)] {
        let params = ConsensusPubKey::public_parameter(&entries, threshold);
        assert_eq!(params.stake_entries, entries.as_slice());
        assert_eq!(params.threshold, threshold);
    }
}

#[test]
fn bls_table_assembles_the_bare_bls_certificate() {
    let validators = validators();
    let entries = bls_table(&validators);
    let signatures = bls_signatures(&validators, &SIGNERS);
    let bare_entries = bare_bls_table(&validators);
    let bare_params = BLSPubKey::public_parameter(&bare_entries, U256::from(THRESHOLD));
    let expected = BLSPubKey::assemble(&bare_params, &signatures).unwrap();
    assert!(matches!(expected, ConsensusQc::Bls(..)));

    let qc = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures).unwrap();
    assert_eq!(qc, expected);
}

#[test]
fn bls_table_checks_its_certificate() {
    let validators = validators();
    let entries = bls_table(&validators);
    let qc = bare_bls_certificate(&validators);

    ConsensusPubKey::check(&params(&entries, THRESHOLD), MESSAGE, &qc).unwrap();
}

#[test]
fn bls_table_rejects_its_certificate_over_other_data() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = bare_bls_certificate(&validators);
    ConsensusPubKey::check(&params, MESSAGE, &qc).unwrap();

    let result = ConsensusPubKey::check(&params, OTHER_MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_table_signers_are_the_bls_forms_in_table_order() {
    let validators = validators();
    let entries = bls_table(&validators);

    let signers = ConsensusPubKey::signers(
        &params(&entries, THRESHOLD),
        &bare_bls_certificate(&validators),
    )
    .unwrap();
    assert_eq!(signers, SIGNERS.map(|index| bls_form(&validators[index])));
}

#[test]
fn bls_table_assemble_rejects_an_index_outside_the_table() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = bls_signatures(&validators, &SIGNERS);
    assert!(ConsensusPubKey::assemble(&params, &signatures).is_ok());

    signatures.insert(entries.len(), bls_signature(&validator(4), MESSAGE));
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_table_assemble_rejects_stake_below_the_threshold() {
    let validators = validators();
    let entries = bls_table(&validators);
    let signatures = bls_signatures(&validators, &SIGNERS[..1]);
    let stake = STAKES[SIGNERS[0]];
    assert!(ConsensusPubKey::assemble(&params(&entries, stake), &signatures).is_ok());

    let result = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn bls_table_assemble_rejects_an_slh_dsa_signature() {
    let validators = validators();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = bls_signatures(&validators, &SIGNERS);
    assert!(ConsensusPubKey::assemble(&params, &signatures).is_ok());

    signatures.insert(
        SIGNERS[1],
        slh_dsa_signature(&validators[SIGNERS[1]], MESSAGE),
    );
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_assembles_the_bare_certificate_and_checks_it() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let params = params(&entries, THRESHOLD);
    let bare_signatures = bare_slh_dsa_signatures(&validators, &SIGNERS);
    let bare_entries = bare_slh_dsa_table(&validators);
    let expected = HybridQc::assemble(
        &HybridQcParams {
            entries: &bare_entries,
            threshold: U256::from(THRESHOLD),
        },
        &bare_signatures,
    )
    .unwrap();

    let qc = ConsensusPubKey::assemble(&params, &consensus_signatures(bare_signatures)).unwrap();
    assert_eq!(qc, ConsensusQc::SlhDsa(expected));
    ConsensusPubKey::check(&params, MESSAGE, &qc).unwrap();
}

#[test]
fn slh_dsa_table_rejects_its_certificate_over_other_data() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let params = params(&entries, THRESHOLD);
    let qc = bare_slh_dsa_certificate(&validators);
    ConsensusPubKey::check(&params, MESSAGE, &qc).unwrap();

    let result = ConsensusPubKey::check(&params, OTHER_MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_rejects_its_certificate_against_a_higher_threshold() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let qc = bare_slh_dsa_certificate(&validators);
    ConsensusPubKey::check(&params(&entries, THRESHOLD), MESSAGE, &qc).unwrap();

    let result = ConsensusPubKey::check(&params(&entries, THRESHOLD + 1), MESSAGE, &qc);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_signers_are_the_slh_dsa_forms_in_table_order() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);

    let signers = ConsensusPubKey::signers(
        &params(&entries, THRESHOLD),
        &bare_slh_dsa_certificate(&validators),
    )
    .unwrap();
    assert_eq!(
        signers,
        SIGNERS.map(|index| slh_dsa_form(&validators[index]))
    );
}

#[test]
fn slh_dsa_table_assemble_rejects_an_index_outside_the_table() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = consensus_signatures(bare_slh_dsa_signatures(&validators, &SIGNERS));
    assert!(ConsensusPubKey::assemble(&params, &signatures).is_ok());

    signatures.insert(entries.len(), slh_dsa_signature(&validator(4), MESSAGE));
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_assemble_rejects_stake_below_the_threshold() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let signatures = consensus_signatures(bare_slh_dsa_signatures(&validators, &SIGNERS[..1]));
    let stake = STAKES[SIGNERS[0]];
    assert!(ConsensusPubKey::assemble(&params(&entries, stake), &signatures).is_ok());

    let result = ConsensusPubKey::assemble(&params(&entries, THRESHOLD), &signatures);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn slh_dsa_table_assemble_rejects_a_bls_signature() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let params = params(&entries, THRESHOLD);
    let mut signatures = consensus_signatures(bare_slh_dsa_signatures(&validators, &SIGNERS));
    assert!(ConsensusPubKey::assemble(&params, &signatures).is_ok());

    signatures.insert(SIGNERS[1], bls_signature(&validators[SIGNERS[1]], MESSAGE));
    let result = ConsensusPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "{result:?}");
}

/// The certificate's signers are in both tables and hold the threshold in both, so only the
/// number of its signer bits is wrong.
#[test]
fn slh_dsa_certificate_with_signer_bits_of_another_length_is_an_error() {
    let validators = validators();
    let entries = slh_dsa_table(&validators);
    let short_entries = &entries[..3];
    let qc = bare_slh_dsa_certificate(&validators);
    let short_qc = bare_slh_dsa_certificate(&validators[..3]);

    for (table, qc) in [(short_entries, &qc), (entries.as_slice(), &short_qc)] {
        let params = params(table, THRESHOLD);
        let bits = qc.signer_bits().len();

        let result = ConsensusPubKey::check(&params, MESSAGE, qc);
        assert!(
            result.is_err(),
            "{bits} bits, {} entries: {result:?}",
            table.len()
        );
        let result = ConsensusPubKey::signers(&params, qc);
        assert!(
            result.is_err(),
            "{bits} bits, {} entries: {result:?}",
            table.len()
        );
    }
}

#[test]
fn bls_certificate_against_an_slh_dsa_table_is_an_error() {
    let validators = validators();
    let bls_entries = bls_table(&validators);
    let qc = bare_bls_certificate(&validators);
    ConsensusPubKey::check(&params(&bls_entries, THRESHOLD), MESSAGE, &qc).unwrap();
    let entries = slh_dsa_table(&validators);
    let params = params(&entries, THRESHOLD);

    let result = ConsensusPubKey::check(&params, MESSAGE, &qc);
    assert!(result.is_err(), "check: {result:?}");
    let result = ConsensusPubKey::signers(&params, &qc);
    assert!(result.is_err(), "signers: {result:?}");
}

#[test]
fn slh_dsa_certificate_against_a_bls_table_is_an_error() {
    let validators = validators();
    let slh_dsa_entries = slh_dsa_table(&validators);
    let qc = bare_slh_dsa_certificate(&validators);
    ConsensusPubKey::check(&params(&slh_dsa_entries, THRESHOLD), MESSAGE, &qc).unwrap();
    let entries = bls_table(&validators);
    let params = params(&entries, THRESHOLD);

    let result = ConsensusPubKey::check(&params, MESSAGE, &qc);
    assert!(result.is_err(), "check: {result:?}");
    let result = ConsensusPubKey::signers(&params, &qc);
    assert!(result.is_err(), "signers: {result:?}");
}

/// Each signer's signature is of the form of its own entry, and the signers hold the threshold.
#[test]
fn mixed_table_assemble_is_an_error_whatever_the_signatures() {
    let validators = validators();
    let mut entries = bls_table(&validators);
    entries[SIGNERS[1]] = slh_dsa_table(&validators).swap_remove(SIGNERS[1]);
    let params = params(&entries, THRESHOLD);
    let bls = bls_signatures(&validators, &SIGNERS);
    let slh_dsa = consensus_signatures(bare_slh_dsa_signatures(&validators, &SIGNERS));
    let mut each_its_own_form = bls.clone();
    each_its_own_form.insert(SIGNERS[1], slh_dsa[&SIGNERS[1]].clone());

    for (name, signatures) in [
        ("BLS", bls),
        ("SLH-DSA", slh_dsa),
        ("each of its entry's form", each_its_own_form),
    ] {
        let result = ConsensusPubKey::assemble(&params, &signatures);
        assert!(result.is_err(), "{name}: {result:?}");
    }
}

/// The entry of another form is not a signer, and the signers' entries verify the certificate.
#[test]
fn mixed_table_check_is_an_error() {
    let validators = validators();
    let non_signer = 3;
    let mut bls_entries = bls_table(&validators);
    bls_entries[non_signer] = slh_dsa_table(&validators).swap_remove(non_signer);
    let mut slh_dsa_entries = slh_dsa_table(&validators);
    slh_dsa_entries[non_signer] = bls_table(&validators).swap_remove(non_signer);

    let cases = [
        (bls_entries, bare_bls_certificate(&validators)),
        (slh_dsa_entries, bare_slh_dsa_certificate(&validators)),
    ];
    for (_, qc) in &cases {
        assert!(!qc.signer_bits()[non_signer]);
    }

    for (entries, qc) in cases {
        let result = ConsensusPubKey::check(&params(&entries, THRESHOLD), MESSAGE, &qc);
        assert!(result.is_err(), "{qc:?}: {result:?}");
    }
}

/// Only a non-signer's entry has the other form, so a `signers` that read only the signers'
/// entries would name them.
#[test]
fn mixed_table_signers_is_an_error() {
    let validators = validators();
    let non_signer = 3;
    let mut bls_entries = bls_table(&validators);
    bls_entries[non_signer] = slh_dsa_table(&validators).swap_remove(non_signer);
    let mut slh_dsa_entries = slh_dsa_table(&validators);
    slh_dsa_entries[non_signer] = bls_table(&validators).swap_remove(non_signer);

    let cases = [
        (bls_entries, bare_bls_certificate(&validators)),
        (slh_dsa_entries, bare_slh_dsa_certificate(&validators)),
    ];
    for (entries, qc) in cases {
        let result = ConsensusPubKey::signers(&params(&entries, THRESHOLD), &qc);
        assert!(result.is_err(), "{qc:?}: {result:?}");
    }
}

/// An empty stake table counts as BLS, as a bare BLS table does: a BLS certificate without signer
/// bits names no signer.
#[test]
fn empty_table_counts_as_bls() {
    let entries: Vec<Entry> = vec![];
    let ConsensusSignature::Bls(signature) = bls_signature(&validator(0), MESSAGE) else {
        panic!("a BLS signature");
    };
    let bls_qc = ConsensusQc::Bls(signature, BitVec::new());

    let signers = ConsensusPubKey::signers(&params(&entries, 0), &bls_qc).unwrap();
    assert_eq!(signers, vec![]);
}

#[test]
fn signer_bits_and_commitment_bytes_of_a_bls_certificate_are_the_bare_keys() {
    let qc = bare_bls_certificate(&validators());

    assert_eq!(ConsensusPubKey::signer_bits(&qc), qc.signer_bits());
    assert_eq!(
        ConsensusPubKey::signer_bits(&qc),
        BLSPubKey::signer_bits(&qc)
    );
    assert_eq!(
        ConsensusPubKey::commitment_bytes(&qc),
        qc.commitment_bytes()
    );
    assert_eq!(
        ConsensusPubKey::commitment_bytes(&qc),
        BLSPubKey::commitment_bytes(&qc)
    );
}

#[test]
fn signer_bits_and_commitment_bytes_of_an_slh_dsa_certificate_are_the_certificates() {
    let qc = bare_slh_dsa_certificate(&validators());

    assert_eq!(ConsensusPubKey::signer_bits(&qc), qc.signer_bits());
    assert_eq!(
        ConsensusPubKey::commitment_bytes(&qc),
        qc.commitment_bytes()
    );
}

/// A BLS certificate of `MESSAGE` by the `SIGNERS`, assembled by the bare BLS key.
fn bare_bls_certificate(validators: &[ConsensusPrivKey]) -> ConsensusQc {
    let entries = bare_bls_table(validators);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    BLSPubKey::assemble(&params, &bls_signatures(validators, &SIGNERS)).unwrap()
}

/// A hybrid certificate of `MESSAGE` by the `SIGNERS`, assembled and checked by the bare
/// certificate type.
fn bare_slh_dsa_certificate(validators: &[ConsensusPrivKey]) -> ConsensusQc {
    let entries = bare_slh_dsa_table(validators);
    let params = HybridQcParams {
        entries: &entries,
        threshold: U256::from(THRESHOLD),
    };
    let certificate =
        HybridQc::assemble(&params, &bare_slh_dsa_signatures(validators, &SIGNERS)).unwrap();
    certificate.check(&params, MESSAGE).unwrap();
    ConsensusQc::SlhDsa(certificate)
}

fn params(entries: &[Entry], threshold: u8) -> QcParams<'_, ConsensusPubKey, ()> {
    QcParams {
        stake_entries: entries,
        threshold: U256::from(threshold),
        agg_sig_pp: (),
    }
}

fn bls_table(validators: &[ConsensusPrivKey]) -> Vec<Entry> {
    table(validators, bls_form)
}

fn slh_dsa_table(validators: &[ConsensusPrivKey]) -> Vec<Entry> {
    table(validators, slh_dsa_form)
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

fn bare_bls_table(validators: &[ConsensusPrivKey]) -> Vec<StakeTableEntry<BLSPubKey>> {
    table(validators, bls_key)
}

fn bare_slh_dsa_table(validators: &[ConsensusPrivKey]) -> Vec<StakeTableEntry<HybridPubKey>> {
    table(validators, slh_dsa_key)
}

/// The BLS signatures of `MESSAGE` by `signers`, each under its index, made by the bare BLS key.
fn bls_signatures(
    validators: &[ConsensusPrivKey],
    signers: &[usize],
) -> BTreeMap<usize, ConsensusSignature> {
    signers
        .iter()
        .map(|&index| (index, bls_signature(&validators[index], MESSAGE)))
        .collect()
}

fn bare_slh_dsa_signatures(
    validators: &[ConsensusPrivKey],
    signers: &[usize],
) -> BTreeMap<usize, HybridSignature> {
    signers
        .iter()
        .map(|&index| {
            let signature = validators[index].hybrid().unwrap().sign(MESSAGE).unwrap();
            (index, signature)
        })
        .collect()
}

fn consensus_signatures(
    signatures: BTreeMap<usize, HybridSignature>,
) -> BTreeMap<usize, ConsensusSignature> {
    signatures
        .into_iter()
        .map(|(index, signature)| (index, ConsensusSignature::SlhDsa(signature)))
        .collect()
}

fn bls_signature(validator: &ConsensusPrivKey, message: &[u8]) -> ConsensusSignature {
    BLSPubKey::sign(validator, message, SchemeId::Bls).unwrap()
}

fn slh_dsa_signature(validator: &ConsensusPrivKey, message: &[u8]) -> ConsensusSignature {
    ConsensusSignature::SlhDsa(validator.hybrid().unwrap().sign(message).unwrap())
}

fn bls_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::Bls(bls_key(validator))
}

fn slh_dsa_form(validator: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::SlhDsa(slh_dsa_key(validator))
}

fn bls_key(validator: &ConsensusPrivKey) -> BLSPubKey {
    BLSPubKey::from(validator.bls())
}

/// The pair of the public keys of `validator`'s SLH-DSA and Ed448 secrets.
fn slh_dsa_key(validator: &ConsensusPrivKey) -> HybridPubKey {
    HybridPubKey::new(
        validator.slh_dsa().unwrap().public_key(),
        validator.ed448().unwrap().public_key(),
    )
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
