//! Reference bytes for the consensus key, signature and certificate.
//!
//! Besides their serialized forms, these types feed three consensus inputs that no decode error
//! guards: the certificate commitment inside every leaf commitment, the DRB seed and the leader
//! order. Nodes that disagree on any of them fork, so each is pinned here for fixed inputs.
//!
//! Every value is built through [`SignatureKey`] and never from the concrete types, so these tests
//! guard the same bytes when `SeqTypes::SignatureKey` or its associated types are rebound.

use alloy::primitives::{U256, hex};
use bitvec::prelude::*;
use committable::{Commitment, Committable};
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    drb::election::generate_stake_cdf,
    simple_certificate::{
        Certificate1, LatestTimeoutSignatures, SimpleCertificate, Threshold, TimeoutCertificate3,
        TimeoutEvidence, TimeoutSignatures, UpgradeCertificate2,
    },
    simple_vote::{LockView, QuorumData2, TimeoutData3, UpgradeProposalData2, Voteable},
    traits::{
        node_implementation::NodeType,
        signature_key::{SchemeId, SignatureKey, StakeTableEntryType},
    },
};
use pretty_assertions::assert_eq;
use sha2::{Digest, Sha256};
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

#[test_log::test]
fn test_reference_consensus_key() {
    let (key, _) = member(0);
    reference_test_without_committable("v7", "consensus_key", &key);

    // `to_bytes` is not serde and carries no tag. It orders leaders and frames requests.
    let bytes = key.to_bytes();
    assert_eq!(hex::encode(&bytes), REFERENCE_KEY_BYTES);
    assert_eq!(Key::from_bytes(&bytes).unwrap(), key);
}

#[test_log::test]
fn test_reference_consensus_signature() {
    let signature = Key::sign(&member(0).1, &MESSAGE, SchemeId::Bls).unwrap();
    reference_test_without_committable("v7", "consensus_signature", &signature);
}

#[test_log::test]
fn test_reference_certificate_signatures() {
    let qc = certificate(&SIGNERS, &MESSAGE);
    reference_test_without_committable("v7", "certificate_signatures", &Some(qc.clone()));
    reference_test_without_committable("v7", "certificate_signatures_none", &None::<Qc>);

    let stake_table = stake_table();
    let params = Key::public_parameter(&stake_table, U256::from(1));
    Key::check(&params, &MESSAGE, &qc).unwrap();
    assert_eq!(
        Key::signers(&params, &qc).unwrap(),
        SIGNERS.map(|index| member(index).0.to_verification_key())
    );
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn test_reference_certificate_commitments() {
    let justify_qc = reference_justify_qc();
    assert_eq!(
        justify_qc.commit().to_string(),
        REFERENCE_CERTIFICATE_COMMITMENT
    );
    assert_eq!(
        reference_timeout_certificate(&justify_qc)
            .commit()
            .to_string(),
        REFERENCE_TIMEOUT_CERTIFICATE_COMMITMENT
    );
    assert_eq!(
        reference_leaf().await.commit().to_string(),
        REFERENCE_LEAF_COMMITMENT
    );
}

/// The bytes `EpochMembershipCoordinator` turns into the DRB seed of an epoch, from the
/// certificate of the epoch root.
#[test_log::test]
fn test_reference_drb_seed() {
    let input = bincode::serialize(&reference_justify_qc().signatures).unwrap();

    assert_eq!(hex::encode(Sha256::digest(&input)), REFERENCE_DRB_SEED);
    // Before `DRB_FIX_VERSION` the seed is the first 32 bytes.
    assert_eq!(hex::encode(&input[..32]), REFERENCE_DRB_SEED_LEGACY);
}

#[test_log::test]
fn test_reference_leader_order() {
    let committee = generate_stake_cdf::<Key, Entry>(stake_table(), DRB_RESULT);

    let order: Vec<u64> = committee.entries().map(member_index).collect();
    assert_eq!(order, REFERENCE_LEADER_ORDER);
    // Covers the hash of the ordered keys, which every leader draw mixes in.
    assert_eq!(
        hex::encode(committee.view_hash(0).to_be_bytes::<64>()),
        REFERENCE_VIEW_HASH
    );
}

/// A leaf whose commitment covers a quorum, an upgrade and a timeout certificate.
async fn reference_leaf() -> Leaf2<SeqTypes> {
    let justify_qc = reference_justify_qc();
    let proposal = NewProposal::<SeqTypes> {
        block_header: reference_header(version(0, 7)).await,
        view_number: ViewNumber::new(3),
        epoch: EpochNumber::new(1),
        view_change_evidence: Some(TimeoutEvidence::V3(reference_timeout_certificate(
            &justify_qc,
        ))),
        justify_qc,
        next_epoch_justify_qc: None,
        upgrade_certificate: Some(reference_upgrade_certificate()),
        next_drb_result: Some([1; 32]),
        state_cert: None,
    };
    proposal.into()
}

fn reference_justify_qc() -> Certificate1<SeqTypes> {
    let data = QuorumData2::<SeqTypes> {
        leaf_commit: Commitment::from_raw([1; 32]),
        epoch: Some(EpochNumber::new(1)),
        block_number: Some(41),
    };
    signed_certificate(data, ViewNumber::new(1), &SIGNERS)
}

fn reference_upgrade_certificate() -> UpgradeCertificate2<SeqTypes> {
    let data = UpgradeProposalData2 {
        old_version: Version { major: 0, minor: 7 },
        new_version: Version { major: 0, minor: 8 },
        decide_by: ViewNumber::new(10),
        new_version_hash: vec![2; 32],
        old_version_last_view: ViewNumber::new(20),
        new_version_first_view: ViewNumber::new(21),
        epoch: EpochNumber::new(1),
    };
    signed_certificate(data, ViewNumber::new(2), &SIGNERS)
}

/// Two groups of signers, so the commitment covers a latest and an earlier lock.
fn reference_timeout_certificate(lock: &Certificate1<SeqTypes>) -> TimeoutCertificate3<SeqTypes> {
    let view = ViewNumber::new(2);
    let epoch = EpochNumber::new(1);
    let signatures = |signers: &[u64], lock| {
        certificate(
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
    data: D,
    view: ViewNumber,
    signers: &[u64],
) -> SimpleCertificate<SeqTypes, D, T>
where
    D: Voteable<SeqTypes> + Committable,
    T: Threshold<SeqTypes>,
{
    let commitment = data.commit();
    let signatures = certificate(signers, commitment.as_ref());
    SimpleCertificate::new(data, commitment, view, Some(signatures), Default::default())
}

/// Sign `data` as the members at `signers`, given in ascending order, and assemble the
/// certificate the way the vote accumulator does.
fn certificate(signers: &[u64], data: &[u8]) -> Qc {
    let stake_table = stake_table();
    let params = Key::public_parameter(&stake_table, U256::from(1));
    let mut bits = bitvec![0; stake_table.len()];
    let signatures: Vec<Signature> = signers
        .iter()
        .map(|&index| {
            bits.set(index as usize, true);
            Key::sign(&member(index).1, data, SchemeId::Bls).unwrap()
        })
        .collect();
    Key::assemble(&params, &bits, &signatures)
}

/// Member `index` holds stake `index + 1`, so an entry's stake names its member.
fn stake_table() -> Vec<Entry> {
    (0..COMMITTEE_SIZE)
        .map(|index| member(index).0.stake_table_entry(U256::from(index + 1)))
        .collect()
}

fn member_index(entry: &Entry) -> u64 {
    entry.stake().to::<u64>() - 1
}

fn member(index: u64) -> (Key, PrivateKey) {
    Key::generated_from_seed_indexed([0; 32], index)
}
