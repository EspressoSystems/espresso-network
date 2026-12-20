//! A `BLSPubKey` is a BLS key, so it signs, verifies and checks the BLS form of the consensus
//! types only. SLH-DSA and Ed448 secrets beside its BLS secret change nothing it does, and a
//! signature or certificate of the SLH-DSA form, a hybrid of SLH-DSA and Ed448, is an error or
//! `false`.
//!
//! These tests pass the dual-scheme types to `BLSPubKey`'s `SignatureKey` methods, so they
//! compile only once `BLSPubKey` binds them.

use std::collections::BTreeMap;

use alloy_primitives::U256;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    ed448::Ed448PrivKey,
    hybrid::{HybridPrivKey, HybridQc, HybridQcParams, HybridSignature},
    signature_key::{BLSPrivKey, BLSPubKey, BLSSignature},
    slh_dsa::SlhDsaPrivKey,
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
};
use jf_signature::{SignatureScheme, bls_over_bn254::BLSOverBN254CurveSignatureScheme};

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"bls key dual forms test message!";
const STAKES: [u8; 4] = [3, 5, 7, 2];
/// Members 1 and 2 hold 12 stake, which meets `THRESHOLD`.
const SIGNERS: [usize; 2] = [1, 2];
const THRESHOLD: u8 = 12;

#[test]
fn seeded_private_key_holds_the_bls_secret_of_its_public_key_only() {
    for index in 0..STAKES.len() as u64 {
        let (public_key, private_key): (BLSPubKey, ConsensusPrivKey) =
            BLSPubKey::generated_from_seed_indexed([0; 32], index);

        assert_eq!(BLSPubKey::from(private_key.bls()), public_key, "{index}");
        assert_eq!(private_key.slh_dsa(), None, "{index}");
    }
}

#[test]
fn from_private_is_the_bls_key_also_with_an_slh_dsa_secret() {
    let (public_key, private_key) = member(0);
    let both = with_slh_dsa(&private_key);

    assert_eq!(BLSPubKey::from_private(&both), public_key);
    assert_eq!(
        BLSPubKey::from_private_for(&both, SchemeId::Bls),
        Some(public_key)
    );
}

#[test]
fn from_private_for_slh_dsa_is_none_also_with_an_slh_dsa_secret() {
    let (_, private_key) = member(0);
    let both = with_slh_dsa(&private_key);

    for key in [private_key, both] {
        assert_eq!(BLSPubKey::from_private_for(&key, SchemeId::Hybrid), None);
    }
}

/// The SLH-DSA and Ed448 secrets do not reach a BLS signature, which has today's bytes.
#[test]
fn sign_with_bls_gives_the_bls_form_of_todays_signature() {
    let (_, private_key) = member(0);
    let both = with_slh_dsa(&private_key);
    let expected = ConsensusSignature::Bls(bls_signature(private_key.bls()));

    for key in [&private_key, &both] {
        let signature = BLSPubKey::sign(key, MESSAGE, SchemeId::Bls).unwrap();
        assert_eq!(signature, expected);
    }
}

/// A `BLSPubKey` cannot name an SLH-DSA key, so it does not sign with one.
#[test]
fn sign_with_slh_dsa_fails_also_with_an_slh_dsa_secret() {
    let (_, private_key) = member(0);
    let both = with_slh_dsa(&private_key);

    for key in [&private_key, &both] {
        let result = BLSPubKey::sign(key, MESSAGE, SchemeId::Hybrid);
        assert!(result.is_err(), "{result:?}");
    }
}

/// The hybrid signature is by the SLH-DSA and Ed448 secrets the key's own private key holds, and
/// it verifies under their public keys.
#[test]
fn validate_rejects_a_valid_slh_dsa_signature() {
    let (public_key, private_key) = member(0);
    let both = with_slh_dsa(&private_key);
    let hybrid = both.hybrid().unwrap();
    let signature = hybrid.sign(MESSAGE).unwrap();
    hybrid.public_key().verify(MESSAGE, &signature).unwrap();
    let bls = BLSPubKey::sign(&both, MESSAGE, SchemeId::Bls).unwrap();
    assert!(public_key.validate(&bls, MESSAGE));

    assert!(!public_key.validate(&ConsensusSignature::Hybrid(signature), MESSAGE));
}

#[test]
fn assemble_rejects_a_map_with_an_slh_dsa_signature() {
    let members = members();
    let entries = stake_table(&members);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let mut signatures = bls_signatures(&members);
    assert!(BLSPubKey::assemble(&params, &signatures).is_ok());

    signatures.insert(SIGNERS[1], ConsensusSignature::Hybrid(slh_dsa_signature()));
    let result = BLSPubKey::assemble(&params, &signatures);
    assert!(result.is_err(), "one SLH-DSA signature: {result:?}");

    let only_slh_dsa: BTreeMap<_, _> = SIGNERS
        .iter()
        .map(|&index| (index, ConsensusSignature::Hybrid(slh_dsa_signature())))
        .collect();
    let result = BLSPubKey::assemble(&params, &only_slh_dsa);
    assert!(result.is_err(), "only SLH-DSA signatures: {result:?}");
}

/// The hybrid certificate holds under its own stake table, and its signer bits fit the BLS stake
/// table and meet its threshold.
#[test]
fn check_rejects_a_well_formed_slh_dsa_certificate() {
    let members = members();
    let entries = stake_table(&members);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    BLSPubKey::check(&params, MESSAGE, &bls_certificate(&members)).unwrap();
    let certificate = slh_dsa_certificate();
    assert_eq!(certificate.signers(), bits![0, 1, 1, 0]);

    let result = BLSPubKey::check(&params, MESSAGE, &ConsensusQc::Hybrid(certificate));
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn signers_of_an_slh_dsa_certificate_is_an_error() {
    let members = members();
    let entries = stake_table(&members);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    let bls_signers = BLSPubKey::signers(&params, &bls_certificate(&members)).unwrap();
    assert_eq!(bls_signers, SIGNERS.map(|index| members[index].0));

    let result = BLSPubKey::signers(&params, &ConsensusQc::Hybrid(slh_dsa_certificate()));
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn signer_bits_and_commitment_bytes_of_an_slh_dsa_certificate_are_the_certificates() {
    let certificate = slh_dsa_certificate();
    let qc = ConsensusQc::Hybrid(certificate.clone());

    assert_eq!(BLSPubKey::signer_bits(&qc), certificate.signers());
    assert_eq!(
        BLSPubKey::commitment_bytes(&qc),
        certificate.commitment_bytes()
    );
}

/// Today's BLS signature of `MESSAGE` by `secret`, made by the BLS scheme itself.
fn bls_signature(secret: &BLSPrivKey) -> BLSSignature {
    BLSOverBN254CurveSignatureScheme::sign(&(), secret, MESSAGE, &mut rand::thread_rng()).unwrap()
}

/// The BLS signatures of `MESSAGE` by the `SIGNERS`, each under its index.
fn bls_signatures(
    members: &[(BLSPubKey, ConsensusPrivKey)],
) -> BTreeMap<usize, ConsensusSignature> {
    SIGNERS
        .iter()
        .map(|&index| {
            let signature = BLSPubKey::sign(&members[index].1, MESSAGE, SchemeId::Bls).unwrap();
            (index, signature)
        })
        .collect()
}

/// A BLS certificate of `MESSAGE` by the `SIGNERS` of a stake table with `STAKES`.
fn bls_certificate(members: &[(BLSPubKey, ConsensusPrivKey)]) -> ConsensusQc {
    let entries = stake_table(members);
    let params = BLSPubKey::public_parameter(&entries, U256::from(THRESHOLD));
    BLSPubKey::assemble(&params, &bls_signatures(members)).unwrap()
}

fn slh_dsa_signature() -> HybridSignature {
    HybridPrivKey::generate().unwrap().sign(MESSAGE).unwrap()
}

/// A hybrid certificate of `MESSAGE` by the `SIGNERS` of a stake table with `STAKES`, checked
/// against that table.
fn slh_dsa_certificate() -> HybridQc {
    let keys: Vec<_> = STAKES
        .iter()
        .map(|_| HybridPrivKey::generate().unwrap())
        .collect();
    let entries: Vec<_> = keys
        .iter()
        .zip(STAKES)
        .map(|(key, stake)| StakeTableEntry {
            stake_key: key.public_key(),
            stake_amount: U256::from(stake),
        })
        .collect();
    let signatures: BTreeMap<_, _> = SIGNERS
        .iter()
        .map(|&index| (index, keys[index].sign(MESSAGE).unwrap()))
        .collect();
    let params = HybridQcParams {
        entries: &entries,
        threshold: U256::from(THRESHOLD),
    };
    let certificate = HybridQc::assemble(&params, &signatures).unwrap();
    certificate.check(&params, MESSAGE).unwrap();
    certificate
}

fn stake_table(
    members: &[(BLSPubKey, ConsensusPrivKey)],
) -> Vec<<BLSPubKey as SignatureKey>::StakeTableEntry> {
    members
        .iter()
        .zip(STAKES)
        .map(|((key, _), stake)| key.stake_table_entry(U256::from(stake)))
        .collect()
}

fn members() -> Vec<(BLSPubKey, ConsensusPrivKey)> {
    (0..STAKES.len()).map(member).collect()
}

fn member(index: usize) -> (BLSPubKey, ConsensusPrivKey) {
    BLSPubKey::generated_from_seed_indexed([0; 32], index as u64)
}

/// `private_key` with a new SLH-DSA secret and a new Ed448 secret beside its BLS secret, enough
/// to sign the SLH-DSA form.
fn with_slh_dsa(private_key: &ConsensusPrivKey) -> ConsensusPrivKey {
    ConsensusPrivKey::new(
        private_key.bls().clone(),
        Some(SlhDsaPrivKey::generate().unwrap()),
    )
    .with_ed448(Some(Ed448PrivKey::generate().unwrap()))
}
