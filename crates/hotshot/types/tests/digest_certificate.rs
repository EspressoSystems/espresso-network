//! The digest form of an SLH-DSA certificate: its signer bits and a digest of its signatures.
//!
//! It keeps the certificate's commitment and names its signers. It holds no signatures, so no key
//! and no stake table may accept it.

use std::collections::BTreeMap;

use alloy_primitives::U256;
use bitvec::prelude::*;
use hotshot_types::{
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc},
    signature_key::{BLSPubKey, BLSSignature},
    slh_dsa::{SlhDsaPrivKey, SlhDsaQc},
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
};
use jf_signature::SignatureError;
use sha2::{Digest, Sha256};
use tagged_base64::TaggedBase64;

/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: &[u8; 32] = b"digest form certificate message!";
/// Each of the four members holds one stake.
const MEMBERS: u64 = 4;
const SIGNERS: [usize; 2] = [1, 2];
const TAG: &str = "SLH_DSA_SHA2_128F_QC_DIGEST";

#[test]
fn the_digest_form_keeps_the_commitment_and_the_signer_bits() {
    let full = certificate(&members());
    let digest = digest_form(&full);

    assert_eq!(digest.commitment_bytes(), full.commitment_bytes());
    assert_eq!(digest.signer_bits(), full.signer_bits());
    assert_eq!(digest.signer_bits(), bits![0, 1, 1, 0]);
    // Equality compares the signatures, which only one of the two holds.
    assert_ne!(digest, full);
}

#[test]
fn the_digest_form_names_the_signers() {
    let members = members();
    let full = certificate(&members);
    let table = table(&members, SchemeId::SlhDsa);
    let params = ConsensusPubKey::public_parameter(&table, U256::from(SIGNERS.len()));

    let signers = ConsensusPubKey::signers(&params, &digest_form(&full)).unwrap();
    assert_eq!(signers, ConsensusPubKey::signers(&params, &full).unwrap());
    assert_eq!(signers, SIGNERS.map(|index| table[index].stake_key));
}

/// The threshold of zero is what a group of a timeout certificate is checked against, so nothing
/// but the missing signatures can fail the check there.
#[test]
fn no_check_passes_the_digest_form() {
    let members = members();
    let full = certificate(&members);
    let digest = digest_form(&full);

    for threshold in [0, SIGNERS.len()] {
        for scheme in [SchemeId::SlhDsa, SchemeId::Bls] {
            let table = table(&members, scheme);
            let params = ConsensusPubKey::public_parameter(&table, U256::from(threshold));
            assert_digest_form_error(ConsensusPubKey::check(&params, MESSAGE, &digest));

            let registered: Vec<_> = members.iter().map(|key| slh_dsa_key(key).into()).collect();
            let result = ConsensusPubKey::check_dual(&params, &registered, MESSAGE, &digest);
            assert_digest_form_error(result);
        }
    }

    let table = table(&members, SchemeId::SlhDsa);
    let params = ConsensusPubKey::public_parameter(&table, U256::from(SIGNERS.len()));
    ConsensusPubKey::check(&params, MESSAGE, &full).unwrap();
}

#[test]
fn a_bare_bls_key_rejects_the_digest_form() {
    let members = members();
    let digest = digest_form(&certificate(&members));
    let table: Vec<_> = members
        .iter()
        .map(|key| BLSPubKey::from_private(key).stake_table_entry(U256::ONE))
        .collect();
    let params = BLSPubKey::public_parameter(&table, U256::ZERO);

    assert_digest_form_error(BLSPubKey::check(&params, MESSAGE, &digest));
    assert!(BLSPubKey::signers(&params, &digest).is_err());
}

#[test]
fn the_digest_form_encodes_as_the_tagged_digest_and_the_signer_bits() {
    let ConsensusQc::SlhDsa(full) = certificate(&members()) else {
        panic!("an SLH-DSA table assembles an SLH-DSA certificate");
    };
    let digest = ConsensusQc::SlhDsaDigest(full.digest().clone());
    let mut hash = Sha256::new();
    for signature in full.signatures() {
        hash.update(signature.as_bytes());
    }
    let pair = pair(TAG, &hash.finalize());

    assert_eq!(
        bincode::serialize(&digest).unwrap(),
        bincode::serialize(&pair).unwrap()
    );
    assert_eq!(
        serde_json::to_string(&digest).unwrap(),
        serde_json::to_string(&pair).unwrap()
    );
    let bytes = bincode::serialize(&digest).unwrap();
    assert_eq!(bincode::deserialize::<ConsensusQc>(&bytes).unwrap(), digest);
    let json = serde_json::to_string(&digest).unwrap();
    assert_eq!(serde_json::from_str::<ConsensusQc>(&json).unwrap(), digest);
}

/// Decoders from before the tag fail on it, and a value under the wrong one of the two tags is
/// not misread.
#[test]
fn the_two_forms_do_not_decode_as_each_other() {
    let full = certificate(&members());
    let digest = bincode::serialize(&digest_form(&full)).unwrap();

    let error = bincode::deserialize::<SlhDsaQc>(&digest).unwrap_err();
    assert_eq!(
        error.to_string(),
        "expected the tag SLH_DSA_SHA2_128F_QC, got SLH_DSA_SHA2_128F_QC_DIGEST"
    );
    assert!(bincode::deserialize::<(BLSSignature, BitVec)>(&digest).is_err());

    // The value of each form under the tag of the other.
    assert_rejected(
        &pair("SLH_DSA_SHA2_128F_QC", &[7; 32]),
        "malformed SLH_DSA_SHA2_128F_QC value",
    );
    let (signatures, _): (TaggedBase64, BitVec) =
        bincode::deserialize(&bincode::serialize(&full).unwrap()).unwrap();
    assert_rejected(
        &pair(TAG, signatures.as_ref()),
        "malformed SLH_DSA_SHA2_128F_QC_DIGEST value: a signatures digest is 32 bytes, got 34176",
    );
}

#[test]
fn a_digest_of_another_length_is_rejected() {
    for len in [0, 31, 33] {
        assert_rejected(
            &pair(TAG, &vec![7; len]),
            &format!("a signatures digest is 32 bytes, got {len}"),
        );
    }
}

fn assert_digest_form_error(result: Result<(), SignatureError>) {
    let error = result.unwrap_err();
    assert!(
        matches!(&error, SignatureError::ParameterError(reason) if reason.contains("digest form")),
        "{error:?}"
    );
}

fn assert_rejected(pair: &(TaggedBase64, BitVec), reason: &str) {
    let error = bincode::deserialize::<ConsensusQc>(&bincode::serialize(pair).unwrap());
    let error = error.unwrap_err().to_string();
    assert!(error.contains(reason), "{error}");
}

fn pair(tag: &str, value: &[u8]) -> (TaggedBase64, BitVec) {
    let signers = bits![0, 1, 1, 0].into();
    (TaggedBase64::new(tag, value).unwrap(), signers)
}

fn digest_form(qc: &ConsensusQc) -> ConsensusQc {
    let ConsensusQc::SlhDsa(certificate) = qc else {
        panic!("only an SLH-DSA certificate has a digest form: {qc:?}");
    };
    ConsensusQc::SlhDsaDigest(certificate.digest().clone())
}

/// The certificate of `MESSAGE` by the `SIGNERS`.
fn certificate(members: &[ConsensusPrivKey]) -> ConsensusQc {
    let table = table(members, SchemeId::SlhDsa);
    let params = ConsensusPubKey::public_parameter(&table, U256::from(SIGNERS.len()));
    let signatures: BTreeMap<_, _> = SIGNERS
        .map(|index| {
            let signature = ConsensusPubKey::sign(&members[index], MESSAGE, SchemeId::SlhDsa);
            (index, signature.unwrap())
        })
        .into();
    ConsensusPubKey::assemble(&params, &signatures).unwrap()
}

fn table(members: &[ConsensusPrivKey], scheme: SchemeId) -> Vec<StakeTableEntry<ConsensusPubKey>> {
    members
        .iter()
        .map(|key| {
            ConsensusPubKey::from_private_for(key, scheme)
                .unwrap()
                .stake_table_entry(U256::ONE)
        })
        .collect()
}

fn slh_dsa_key(key: &ConsensusPrivKey) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(key, SchemeId::SlhDsa).unwrap()
}

fn members() -> Vec<ConsensusPrivKey> {
    (0..MEMBERS)
        .map(|index| {
            let (_, key) = BLSPubKey::generated_from_seed_indexed([0; 32], index);
            ConsensusPrivKey::new(key.bls().clone(), Some(SlhDsaPrivKey::generate().unwrap()))
        })
        .collect()
}
