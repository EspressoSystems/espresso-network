//! Reference bytes for the consensus key, signature and certificate.
//!
//! Besides their serialized forms, these types feed three consensus inputs that no decode error
//! guards: the certificate commitment inside every leaf commitment, the DRB seed and the leader
//! order. Nodes that disagree on any of them fork, so each is pinned here for fixed inputs.
//!
//! Every BLS value is built through [`SignatureKey`] and never from the concrete types, so these
//! tests guard the same bytes when `SeqTypes::SignatureKey` or its associated types are rebound.
//!
//! The SLH-DSA values are those of an epoch selected at the signing version. A node signs the
//! hedged variant of FIPS 205, which gives other bytes on every call, so the pinned signatures are
//! of the deterministic variant: see [`sign`].

use std::collections::BTreeMap;

use alloy::primitives::{U256, hex};
use committable::{Commitment, Committable};
use fips205::{
    slh_dsa_sha2_128f,
    traits::{SerDes, Signer},
};
use hotshot_types::{
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    data::{EpochNumber, Leaf2, ViewNumber},
    drb::{drb_seed, election::generate_stake_cdf},
    simple_certificate::{
        Certificate1, LatestTimeoutSignatures, SimpleCertificate, Threshold, TimeoutCertificate3,
        TimeoutEvidence, TimeoutSignatures, UpgradeCertificate2,
    },
    simple_vote::{LockView, QuorumData2, TimeoutData3, UpgradeProposalData2, Voteable},
    slh_dsa::{ConsensusParameterSet, ParameterSet, SlhDsaPrivKey, SlhDsaSignature},
    traits::{
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey, StakeTableEntryType},
    },
};
use pretty_assertions::assert_eq;
use vbs::version::Version;
use versions::version;

use super::{reference_header, reference_test_without_committable};
use crate::{NewProposal, SeqTypes};

type Key = <SeqTypes as NodeType>::SignatureKey;
type PrivateKey = <Key as SignatureKey>::PrivateKey;
type Signature = <Key as SignatureKey>::PureAssembledSignatureType;
type Qc = <Key as SignatureKey>::QcType;
type Entry = <Key as SignatureKey>::StakeTableEntry;

const COMMITTEE_SIZE: u64 = 4;
/// Leaves one member out, so the signer bit vector has a clear bit.
const SIGNERS: [u64; 3] = [0, 2, 3];
/// 32 bytes, the length of the vote commitment a certificate signs.
const MESSAGE: [u8; 32] = [7; 32];
const DRB_RESULT: [u8; 32] = [9; 32];

const REFERENCE_KEY_BYTES: &str = "6d0b334be40a62f5228f6836d15a92f1ab2db4649bf7936b4eed8f523d2e321d42054c4dcb516ac8f0e366a076f4ced96e35aa8fbf5090439692981af380260d";
const REFERENCE_CERTIFICATE_COMMITMENT: &str =
    "COMMIT~gfWw7U_PLVh-cwvwpd4UwaQxV2fKyi6fYxd9M733Y88b";
const REFERENCE_TIMEOUT_CERTIFICATE_COMMITMENT: &str =
    "COMMIT~g7h_uIMhe5b47liVO22UMNabLF7pKlvY8cQGTncgTnmp";
const REFERENCE_LEAF_COMMITMENT: &str = "COMMIT~G13vbyy4l6ywfi7Idb2-eqXjebCpCU9CBSYd-_3tZN2t";
const REFERENCE_DRB_SEED: &str = "ef67e15cc146d52adc11f8dc61da35f894334e4c8fd1cd014bf4f41fa6308fbf";
const REFERENCE_DRB_SEED_LEGACY: &str =
    "0158000000000000000700000000000000424c535f5349474000000000000000";
const REFERENCE_LEADER_ORDER: [u64; COMMITTEE_SIZE as usize] = [2, 0, 3, 1];
const REFERENCE_VIEW_HASH: &str = "787dbf901120c3da206e5136a14dccf917f0c9739b72b225c7f2f51493d0daa5a297c8c7981a3419ce765e4b1ef9a43aef9fba23c2cf9b448852dfbf9a4c2bd7";

const REFERENCE_SLH_DSA_KEY_BYTES: &str =
    "01010101010101010101010101010101c3e7d8fb91aa2cf26e2aa38f89446094";
const REFERENCE_SLH_DSA_CERTIFICATE_COMMITMENT: &str =
    "COMMIT~CwlTw48Dpiq58b5bHDZXRAFWuCnzmz4SVk2kFaAs4fh2";
const REFERENCE_SLH_DSA_TIMEOUT_CERTIFICATE_COMMITMENT: &str =
    "COMMIT~rVRXU1RwxHF95cQB5y3tE_2R9MX6Eo1cGJ5tZWWzz2Bu";
const REFERENCE_SLH_DSA_LEAF_COMMITMENT: &str =
    "COMMIT~IJBTdLhYx2YnxIZNc6b2oVeIAqOo0QPePQ381hWgIXNN";
const REFERENCE_SLH_DSA_DRB_SEED: &str =
    "3ded4ed15eb0a3a2db15dfd48b07ba1934d6328714f92ba62f793726e92dc918";
const REFERENCE_SLH_DSA_LEADER_ORDER: [u64; COMMITTEE_SIZE as usize] = [0, 2, 1, 3];
const REFERENCE_SLH_DSA_VIEW_HASH: &str = "9cd69975fce455f0d9d75ce156f8aa3cf3f35b19a30cf86f3cb6a561cdab01c42e30b1accf92a566f662353fe5cf74f751df8d8ecba4da3bc095efc853b16288";

#[test_log::test]
fn test_reference_consensus_key() {
    let (key, _) = member(SchemeId::Bls, 0);
    reference_test_without_committable("v7", "consensus_key", &key);

    // `to_bytes` is not serde and carries no tag. It orders leaders and frames requests.
    let bytes = key.to_bytes();
    assert_eq!(hex::encode(&bytes), REFERENCE_KEY_BYTES);
    assert_eq!(Key::from_bytes(&bytes).unwrap(), key);
}

#[test_log::test]
fn test_reference_consensus_signature() {
    let signature = sign(SchemeId::Bls, &member(SchemeId::Bls, 0).1, &MESSAGE);
    reference_test_without_committable("v7", "consensus_signature", &signature);
}

#[test_log::test]
fn test_reference_certificate_signatures() {
    let qc = certificate(SchemeId::Bls, &SIGNERS, &MESSAGE);
    reference_test_without_committable("v7", "certificate_signatures", &Some(qc.clone()));
    reference_test_without_committable("v7", "certificate_signatures_none", &None::<Qc>);

    assert_signed_by(SchemeId::Bls, &qc, &SIGNERS);
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_reference_certificate_commitments() {
    let justify_qc = reference_justify_qc(SchemeId::Bls);
    assert_eq!(
        justify_qc.commit().to_string(),
        REFERENCE_CERTIFICATE_COMMITMENT
    );
    assert_eq!(
        reference_timeout_certificate(SchemeId::Bls, &justify_qc)
            .commit()
            .to_string(),
        REFERENCE_TIMEOUT_CERTIFICATE_COMMITMENT
    );
    assert_eq!(
        reference_leaf(SchemeId::Bls, version(0, 7))
            .await
            .commit()
            .to_string(),
        REFERENCE_LEAF_COMMITMENT
    );
}

/// The DRB seed of an epoch, from the certificate of the epoch root.
#[test_log::test]
fn test_reference_drb_seed() {
    let root_qc = reference_justify_qc(SchemeId::Bls);

    let seed = drb_seed(&root_qc, version(0, 7)).unwrap();
    assert_eq!(hex::encode(seed), REFERENCE_DRB_SEED);
    let seed = drb_seed(&root_qc, version(0, 4)).unwrap();
    assert_eq!(hex::encode(seed), REFERENCE_DRB_SEED_LEGACY);
}

#[test_log::test]
fn test_reference_leader_order() {
    let committee = generate_stake_cdf::<Key, Entry>(stake_table(SchemeId::Bls), DRB_RESULT);

    let order: Vec<u64> = committee.entries().map(member_index).collect();
    assert_eq!(order, REFERENCE_LEADER_ORDER);
    // Covers the hash of the ordered keys, which every leader draw mixes in.
    assert_eq!(
        hex::encode(committee.view_hash(0).to_be_bytes::<64>()),
        REFERENCE_VIEW_HASH
    );
}

#[test_log::test]
fn test_reference_slh_dsa_consensus_key() {
    let (key, _) = member(SchemeId::SlhDsa, 0);
    reference_test_without_committable("v8", "consensus_key_slh_dsa", &key);

    // The raw key, which is shorter than a BLS key: the length is what tells the two apart.
    let bytes = key.to_bytes();
    assert_eq!(hex::encode(&bytes), REFERENCE_SLH_DSA_KEY_BYTES);
    assert_eq!(Key::from_bytes(&bytes).unwrap(), key);
}

#[test_log::test]
fn test_reference_slh_dsa_consensus_signature() {
    let (key, private_key) = member(SchemeId::SlhDsa, 0);
    let signature = sign(SchemeId::SlhDsa, &private_key, &MESSAGE);
    reference_test_without_committable("v8", "consensus_signature_slh_dsa", &signature);

    // A node verifies the pinned deterministic signature as it does a hedged one.
    assert!(key.validate(&signature, &MESSAGE));
}

#[test_log::test]
fn test_reference_slh_dsa_certificate_signatures() {
    let qc = certificate(SchemeId::SlhDsa, &SIGNERS, &MESSAGE);
    reference_test_without_committable("v8", "certificate_signatures_slh_dsa", &Some(qc.clone()));

    assert_signed_by(SchemeId::SlhDsa, &qc, &SIGNERS);
}

/// The digest form of the certificate [`test_reference_slh_dsa_certificate_signatures`] pins.
#[test_log::test]
fn test_reference_slh_dsa_certificate_digest() {
    let full = certificate(SchemeId::SlhDsa, &SIGNERS, &MESSAGE);
    let digest = digest_form(&full);
    reference_test_without_committable(
        "v8",
        "certificate_signatures_slh_dsa_digest",
        &Some(digest),
    );
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_reference_slh_dsa_certificate_commitments() {
    let justify_qc = reference_justify_qc(SchemeId::SlhDsa);
    assert_eq!(
        justify_qc.commit().to_string(),
        REFERENCE_SLH_DSA_CERTIFICATE_COMMITMENT
    );
    let mut digest = justify_qc.clone();
    digest.signatures = Some(digest_form(justify_qc.signatures.as_ref().unwrap()));
    assert_eq!(
        digest.commit().to_string(),
        REFERENCE_SLH_DSA_CERTIFICATE_COMMITMENT
    );
    assert_eq!(
        reference_timeout_certificate(SchemeId::SlhDsa, &justify_qc)
            .commit()
            .to_string(),
        REFERENCE_SLH_DSA_TIMEOUT_CERTIFICATE_COMMITMENT
    );
    assert_eq!(
        reference_leaf(SchemeId::SlhDsa, version(0, 8))
            .await
            .commit()
            .to_string(),
        REFERENCE_SLH_DSA_LEAF_COMMITMENT
    );
}

/// The seed is of the certificate's commitment bytes at any version, so a node that holds the
/// digest form of the certificate computes the same one.
#[test_log::test]
fn test_reference_slh_dsa_drb_seed() {
    let full = reference_justify_qc(SchemeId::SlhDsa);
    let mut digest = full.clone();
    digest.signatures = Some(digest_form(full.signatures.as_ref().unwrap()));

    for root_version in [version(0, 4), version(0, 8)] {
        for (form, root_qc) in [("full", &full), ("digest", &digest)] {
            assert_eq!(
                hex::encode(drb_seed(root_qc, root_version).unwrap()),
                REFERENCE_SLH_DSA_DRB_SEED,
                "{form} certificate, {root_version}"
            );
        }
    }
}

#[test_log::test]
fn test_reference_slh_dsa_leader_order() {
    let committee = generate_stake_cdf::<Key, Entry>(stake_table(SchemeId::SlhDsa), DRB_RESULT);

    let order: Vec<u64> = committee.entries().map(member_index).collect();
    assert_eq!(order, REFERENCE_SLH_DSA_LEADER_ORDER);
    assert_eq!(
        hex::encode(committee.view_hash(0).to_be_bytes::<64>()),
        REFERENCE_SLH_DSA_VIEW_HASH
    );
}

fn digest_form(qc: &Qc) -> Qc {
    let ConsensusQc::SlhDsa(certificate) = qc else {
        panic!("only an SLH-DSA certificate has a digest form: {qc:?}");
    };
    ConsensusQc::SlhDsaDigest(certificate.digest().clone())
}

/// Checks `qc` against the committee of `scheme`, and that it names the members at `signers`.
fn assert_signed_by(scheme: SchemeId, qc: &Qc, signers: &[u64]) {
    let stake_table = stake_table(scheme);
    let params = Key::public_parameter(&stake_table, U256::from(1));
    Key::check(&params, &MESSAGE, qc).unwrap();
    let expected: Vec<Key> = signers
        .iter()
        .map(|&index| member(scheme, index).0.to_verification_key())
        .collect();
    assert_eq!(Key::signers(&params, qc).unwrap(), expected);
}

/// A leaf of `header_version` whose commitment covers a quorum, an upgrade and a timeout
/// certificate, each signed with `scheme`.
async fn reference_leaf(scheme: SchemeId, header_version: Version) -> Leaf2<SeqTypes> {
    let justify_qc = reference_justify_qc(scheme);
    let proposal = NewProposal::<SeqTypes> {
        block_header: reference_header(header_version).await,
        view_number: ViewNumber::new(3),
        epoch: EpochNumber::new(1),
        view_change_evidence: Some(TimeoutEvidence::V3(reference_timeout_certificate(
            scheme,
            &justify_qc,
        ))),
        justify_qc,
        next_epoch_justify_qc: None,
        upgrade_certificate: Some(reference_upgrade_certificate(scheme)),
        next_drb_result: Some([1; 32]),
        state_cert: None,
    };
    proposal.into()
}

fn reference_justify_qc(scheme: SchemeId) -> Certificate1<SeqTypes> {
    let data = QuorumData2::<SeqTypes> {
        leaf_commit: Commitment::from_raw([1; 32]),
        epoch: Some(EpochNumber::new(1)),
        block_number: Some(41),
    };
    signed_certificate(scheme, data, ViewNumber::new(1), &SIGNERS)
}

fn reference_upgrade_certificate(scheme: SchemeId) -> UpgradeCertificate2<SeqTypes> {
    let data = UpgradeProposalData2 {
        old_version: Version { major: 0, minor: 7 },
        new_version: Version { major: 0, minor: 8 },
        decide_by: ViewNumber::new(10),
        new_version_hash: vec![2; 32],
        old_version_last_view: ViewNumber::new(20),
        new_version_first_view: ViewNumber::new(21),
        epoch: EpochNumber::new(1),
    };
    signed_certificate(scheme, data, ViewNumber::new(2), &SIGNERS)
}

/// Two groups of signers, so the commitment covers a latest and an earlier lock.
fn reference_timeout_certificate(
    scheme: SchemeId,
    lock: &Certificate1<SeqTypes>,
) -> TimeoutCertificate3<SeqTypes> {
    let view = ViewNumber::new(2);
    let epoch = EpochNumber::new(1);
    let signatures = |signers: &[u64], lock| {
        certificate(
            scheme,
            signers,
            TimeoutData3 { view, epoch, lock }.commit().as_ref(),
        )
    };
    TimeoutCertificate3 {
        view_number: view,
        epoch,
        latest: LatestTimeoutSignatures {
            lock_cert: Some(lock.clone()),
            signatures: signatures(&[0, 2], Some(LockView::of(lock))),
        },
        earlier: vec![TimeoutSignatures {
            lock: None,
            signatures: signatures(&[3], None),
        }],
    }
}

fn signed_certificate<D, T>(
    scheme: SchemeId,
    data: D,
    view: ViewNumber,
    signers: &[u64],
) -> SimpleCertificate<SeqTypes, D, T>
where
    D: Voteable<SeqTypes> + Committable,
    T: Threshold<SeqTypes>,
{
    let commitment = data.commit();
    let signatures = certificate(scheme, signers, commitment.as_ref());
    SimpleCertificate::new(data, commitment, view, Some(signatures), Default::default())
}

/// Sign `data` as the members at `signers` of the committee of `scheme`, and assemble the
/// certificate the way the vote accumulator does.
fn certificate(scheme: SchemeId, signers: &[u64], data: &[u8]) -> Qc {
    let stake_table = stake_table(scheme);
    let params = Key::public_parameter(&stake_table, U256::from(1));
    let signatures: BTreeMap<usize, Signature> = signers
        .iter()
        .map(|&index| {
            let signature = sign(scheme, &member(scheme, index).1, data);
            (index as usize, signature)
        })
        .collect();
    Key::assemble(&params, &signatures).unwrap()
}

/// `private_key`'s signature of `data` with `scheme`.
///
/// An SLH-DSA signature is of the deterministic variant of FIPS 205, which takes `PK.seed` where
/// a node's hedged signature takes fresh randomness. The two differ in nothing a verifier reads,
/// so the pinned bytes are a signature that every node accepts. Consensus has no call for it, so
/// `fips205` signs it, with the parameter set named here: a change of the consensus set fails
/// these tests until the vectors follow.
fn sign(scheme: SchemeId, private_key: &PrivateKey, data: &[u8]) -> Signature {
    match scheme {
        SchemeId::Bls => Key::sign(private_key, data, scheme).unwrap(),
        SchemeId::SlhDsa => {
            let secret = private_key.slh_dsa().expect("an SLH-DSA member").to_bytes();
            let secret = secret.as_slice().try_into().unwrap();
            let signature = slh_dsa_sha2_128f::PrivateKey::try_from_bytes(secret)
                .unwrap()
                .try_sign(data, b"", false)
                .unwrap();
            ConsensusSignature::SlhDsa(SlhDsaSignature::try_from(signature.as_slice()).unwrap())
        },
    }
}

/// The committee whose keys are of `scheme`. Member `index` holds stake `index + 1`, so an
/// entry's stake names its member.
fn stake_table(scheme: SchemeId) -> Vec<Entry> {
    (0..COMMITTEE_SIZE)
        .map(|index| {
            let (key, _) = member(scheme, index);
            key.stake_table_entry(U256::from(index + 1))
        })
        .collect()
}

fn member_index(entry: &Entry) -> u64 {
    entry.stake().to::<u64>() - 1
}

/// Member `index`: its key of `scheme`, and its private key, which holds an SLH-DSA secret
/// only for that scheme.
fn member(scheme: SchemeId, index: u64) -> (Key, PrivateKey) {
    let (bls_key, bls_private_key) = Key::generated_from_seed_indexed([0; 32], index);
    match scheme {
        SchemeId::Bls => (bls_key, bls_private_key),
        SchemeId::SlhDsa => {
            let seed = [index as u8 + 1; ConsensusParameterSet::SEED_LEN];
            let secret = SlhDsaPrivKey::from_seed(&seed).unwrap();
            let private_key = ConsensusPrivKey::new(bls_private_key.bls().clone(), Some(secret));
            let key = Key::from_private_for(&private_key, scheme).expect("an SLH-DSA secret");
            (key, private_key)
        },
    }
}
