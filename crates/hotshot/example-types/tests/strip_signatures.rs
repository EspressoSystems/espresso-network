//! A leaf keeps its commitment without the signatures of its SLH-DSA certificates, and takes back
//! only the signatures it had.

use std::{collections::BTreeMap, marker::PhantomData};

use alloy::primitives::U256;
use committable::{Commitment, Committable};
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestMetadata},
    node_types::TestTypes,
};
use hotshot_types::{
    consensus_signature::{ConsensusPrivKey, ConsensusQc},
    data::{
        EpochNumber, Leaf2, QuorumProposal2, QuorumProposalWrapper, VidCommitment,
        ViewChangeEvidence2, ViewNumber, digest_form::HasDigestForm, strip::StripSignatures,
    },
    signature_key::BLSPubKey,
    simple_certificate::{
        Certificate2, LatestTimeoutSignatures, QuorumCertificate2, SimpleCertificate, Threshold,
        TimeoutCertificate3, TimeoutSignatures,
    },
    simple_vote::{
        NextEpochQuorumData2, QuorumData2, TimeoutData2, UpgradeProposalData,
        ViewSyncFinalizeData2, Vote2Data, Voteable,
    },
    slh_dsa::{
        CertificateError, CertificateParams, ConsensusParameterSet, ParameterSet, SlhDsaPrivKey,
        SlhDsaQc,
    },
    stake_table::StakeTableEntry,
    traits::signature_key::{SchemeId, SignatureKey},
    utils::BuilderCommitment,
};
use sha2::{Digest, Sha256};
use versions::{SLH_DSA_VERSION, TIMEOUT_EPOCH_VERSION};

const VIEW: ViewNumber = ViewNumber::new(1);
const EPOCH: EpochNumber = EpochNumber::new(1);
const SIGNERS: usize = 2;
const SIGNATURE_LEN: usize = ConsensusParameterSet::SIGNATURE_LEN;

#[test]
fn a_stripped_leaf_has_the_commitment_and_no_signatures() {
    for (evidence, certificates) in evidence_forms() {
        let leaf = leaf(slh_dsa_certificate(), evidence);
        let (stripped, signatures) = leaf.clone().strip_signatures();

        assert_eq!(stripped.commit(), leaf.commit());
        // Equality compares signatures.
        assert_ne!(stripped, leaf);
        // Every certificate of the leaf has other signatures, so none hides another.
        assert_eq!(signatures.len(), certificates);
        for (digest, signatures) in &signatures {
            assert_eq!(signatures.len(), SIGNERS * SIGNATURE_LEN);
            assert_eq!(digest.0, <[u8; 32]>::from(Sha256::digest(signatures)));
        }
        let size = bincode::serialized_size(&stripped).unwrap();
        assert!(size < SIGNATURE_LEN as u64, "{size} bytes");
    }
}

#[test]
fn a_leaf_is_restored_from_its_signatures() {
    for (evidence, _) in evidence_forms() {
        let leaf = leaf(slh_dsa_certificate(), evidence);
        let (stripped, signatures) = leaf.clone().strip_signatures();

        let restored = stripped.restore_signatures(&signatures).unwrap();
        assert_eq!(restored.commit(), leaf.commit());
        assert_eq!(restored, leaf);
    }
}

#[test]
fn wrong_signatures_are_an_error_in_every_certificate() {
    let (evidence, _) = timeout3_evidence(slh_dsa_certificate());
    let (stripped, signatures) = leaf(slh_dsa_certificate(), evidence).strip_signatures();
    let (_, other) = slh_dsa_certificate().strip_signatures().unwrap();

    for digest in signatures.keys() {
        let restore = |bytes: &[u8]| {
            let mut signatures = signatures.clone();
            signatures.insert(*digest, bytes.to_vec());
            stripped
                .clone()
                .restore_signatures(&signatures)
                .unwrap_err()
        };
        let error = restore(&other);
        assert!(
            matches!(error, CertificateError::DigestMismatch),
            "{error:?}"
        );
        let error = restore(&signatures[digest][..SIGNATURE_LEN]);
        assert!(
            matches!(
                error,
                CertificateError::SignatureCount {
                    signatures: 1,
                    signers: SIGNERS
                }
            ),
            "{error:?}"
        );
    }
}

/// A node may have deleted the signatures of one certificate and kept those of another.
#[test]
fn a_certificate_without_stored_signatures_stays_in_digest_form() {
    let (evidence, _) = timeout3_evidence(slh_dsa_certificate());
    let leaf = leaf(slh_dsa_certificate(), evidence);
    let (stripped, signatures) = leaf.clone().strip_signatures();
    let ConsensusQc::SlhDsaDigest(digest) = stripped.justify_qc().signatures.as_ref().unwrap()
    else {
        panic!("the justify QC is stripped");
    };
    let mut rest = signatures.clone();
    rest.remove(&digest.signatures_digest()).unwrap();

    let restored = stripped.clone().restore_signatures(&rest).unwrap();
    assert!(restored.justify_qc().has_digest_form());
    assert!(!restored.has_digest_form_beside_justify_qc());
    assert_eq!(restored.commit(), leaf.commit());

    let restored = stripped.restore_signatures(&BTreeMap::new()).unwrap();
    assert_eq!(restored.commit(), leaf.commit());
    assert_eq!(restored.restore_signatures(&signatures).unwrap(), leaf);
}

/// After a timeout, a leaf often extends the lock of its timeout certificate, so its justify QC
/// and the lock certificate are the same certificate.
#[test]
fn certificates_with_the_same_signatures_share_them() {
    let justify_qc = slh_dsa_certificate();
    let (evidence, certificates) = timeout3_evidence(justify_qc.clone());
    let leaf = leaf(justify_qc, evidence);

    let (stripped, signatures) = leaf.clone().strip_signatures();
    assert_eq!(signatures.len(), certificates - 1);
    assert_eq!(stripped.restore_signatures(&signatures).unwrap(), leaf);
}

#[test]
fn stripping_leaves_other_certificates_as_they_are() {
    let (_, bls_key) = BLSPubKey::generated_from_seed_indexed([0; 32], 0);
    let key = ConsensusPrivKey::new(
        bls_key.bls().clone(),
        Some(SlhDsaPrivKey::generate().unwrap()),
    );
    let bls = bls_certificate(&key);
    let ConsensusQc::Bls(aggregate, _) = &bls else {
        panic!("a BLS table assembles a BLS certificate");
    };
    let ConsensusQc::SlhDsa(certificate) = slh_dsa_certificate() else {
        panic!("an SLH-DSA table assembles an SLH-DSA certificate");
    };
    let digest = ConsensusQc::SlhDsaDigest(certificate.digest().clone());
    let dual = ConsensusQc::Dual(aggregate.clone(), certificate);

    for qc in [bls, dual, digest] {
        let certificate: QuorumCertificate2<TestTypes> = signed(quorum_data(), qc);
        let (stripped, signatures) = certificate.clone().strip_signatures();
        assert_eq!(stripped, certificate);
        assert_eq!(signatures, BTreeMap::new());
    }
}

/// A `Certificate2` is stored on its own, outside a leaf.
#[test]
fn a_certificate_is_stripped_and_restored_on_its_own() {
    let data = Vote2Data::<TestTypes> {
        leaf_commit: Commitment::from_raw([1; 32]),
        epoch: EPOCH,
        block_number: 1,
    };
    let certificate: Certificate2<TestTypes> = signed(data, slh_dsa_certificate());

    let (stripped, signatures) = certificate.clone().strip_signatures();
    assert!(stripped.has_digest_form());
    assert_eq!(stripped.commit(), certificate.commit());
    assert_eq!(
        stripped.restore_signatures(&signatures).unwrap(),
        certificate
    );
}

/// A leaf with a certificate in every place that can hold one, each with signatures of its own but
/// for `justify_qc` and those in `evidence`.
fn leaf(justify_qc: ConsensusQc, evidence: ViewChangeEvidence2<TestTypes>) -> Leaf2<TestTypes> {
    let next_epoch_data = NextEpochQuorumData2::from(quorum_data());
    let proposal = QuorumProposal2 {
        block_header: header(),
        view_number: VIEW + 2,
        epoch: Some(EPOCH),
        justify_qc: signed(quorum_data(), justify_qc),
        next_epoch_justify_qc: Some(signed(next_epoch_data, slh_dsa_certificate())),
        upgrade_certificate: Some(signed(upgrade_data(), slh_dsa_certificate())),
        view_change_evidence: Some(evidence),
        next_drb_result: None,
        state_cert: None,
    };
    Leaf2::from_quorum_proposal(&QuorumProposalWrapper { proposal })
}

/// Each form of view change evidence, with the number of certificates in a [`leaf`] that has it.
fn evidence_forms() -> [(ViewChangeEvidence2<TestTypes>, usize); 3] {
    let timeout = TimeoutData2 {
        view: VIEW,
        epoch: Some(EPOCH),
    };
    let view_sync = ViewSyncFinalizeData2 {
        relay: 0,
        round: VIEW,
        epoch: Some(EPOCH),
    };
    [
        (
            ViewChangeEvidence2::Timeout(signed(timeout, slh_dsa_certificate())),
            4,
        ),
        (
            ViewChangeEvidence2::ViewSync(signed(view_sync, slh_dsa_certificate())),
            4,
        ),
        timeout3_evidence(slh_dsa_certificate()),
    ]
}

/// A timeout certificate of three groups of signers, the latest locked on what `lock` signs.
fn timeout3_evidence(lock: ConsensusQc) -> (ViewChangeEvidence2<TestTypes>, usize) {
    let group = || TimeoutSignatures {
        lock: None,
        signatures: slh_dsa_certificate(),
    };
    let certificate = TimeoutCertificate3 {
        view_number: VIEW + 1,
        epoch: EPOCH,
        latest: LatestTimeoutSignatures {
            lock_cert: Some(signed(quorum_data(), lock)),
            signatures: slh_dsa_certificate(),
        },
        earlier: vec![group(), group()],
    };
    (ViewChangeEvidence2::Timeout3(certificate), 7)
}

/// A certificate of `data` that holds `qc`, whose signatures do not sign it: neither direction
/// verifies them.
fn signed<V: Voteable<TestTypes> + 'static, S: Threshold<TestTypes>>(
    data: V,
    qc: ConsensusQc,
) -> SimpleCertificate<TestTypes, V, S> {
    let commitment = data.commit();
    SimpleCertificate::new(data, commitment, VIEW, Some(qc), PhantomData)
}

/// An SLH-DSA certificate by new keys, so no two have the same signatures.
fn slh_dsa_certificate() -> ConsensusQc {
    let keys = [(); SIGNERS].map(|()| SlhDsaPrivKey::generate().unwrap());
    let entries = keys.each_ref().map(|key| StakeTableEntry {
        stake_key: key.public_key(),
        stake_amount: U256::ONE,
    });
    let params = CertificateParams {
        entries: &entries,
        threshold: U256::from(SIGNERS),
    };
    let signatures = keys
        .iter()
        .map(|key| key.sign(b"any message").unwrap())
        .enumerate()
        .collect();
    ConsensusQc::SlhDsa(SlhDsaQc::assemble(&params, &signatures).unwrap())
}

fn bls_certificate(key: &ConsensusPrivKey) -> ConsensusQc {
    let entries = [BLSPubKey::from_private(key).stake_table_entry(U256::ONE)];
    let params = BLSPubKey::public_parameter(&entries, U256::ONE);
    let signature = BLSPubKey::sign(key, &[7; 32], SchemeId::Bls).unwrap();
    BLSPubKey::assemble(&params, &BTreeMap::from([(0, signature)])).unwrap()
}

fn quorum_data() -> QuorumData2<TestTypes> {
    QuorumData2 {
        leaf_commit: Commitment::from_raw([1; 32]),
        epoch: Some(EPOCH),
        block_number: Some(1),
    }
}

fn upgrade_data() -> UpgradeProposalData {
    UpgradeProposalData {
        old_version: TIMEOUT_EPOCH_VERSION,
        new_version: SLH_DSA_VERSION,
        decide_by: VIEW,
        new_version_hash: vec![],
        old_version_last_view: VIEW,
        new_version_first_view: VIEW + 1,
    }
}

fn header() -> TestBlockHeader {
    TestBlockHeader {
        block_number: 2,
        payload_commitment: VidCommitment::default(),
        builder_commitment: BuilderCommitment::from_bytes([]),
        metadata: TestMetadata {
            num_transactions: 0,
        },
        timestamp: 0,
        timestamp_millis: 0,
        random: 0,
        version: SLH_DSA_VERSION,
        parent_leaf_commitment: quorum_data().leaf_commit.into(),
    }
}
