//! In an SLH-DSA epoch a signature is hybrid: an SLH-DSA half and an Ed448
//! half. A signature whose Ed448 half is a valid signature of the same data by
//! another Ed448 key than the signer's registered one is refused at each check:
//! the vote accumulator, the proposal validator and the certificate verifier.
//!
//! Every validator here is a dual-key validator, named by its BLS key in
//! [`FIRST_EPOCH`] and by its SLH-DSA and Ed448 key pair from
//! [`SLH_DSA_EPOCH`] on. Certificates are assembled without checks, as
//! `HybridQc::assemble` does, so a bad half reaches the check under test.

use std::{
    collections::BTreeMap, fmt::Debug, marker::PhantomData, num::NonZeroU64, time::Duration,
};

use alloy::primitives::U256;
use committable::{Commitment, Committable, RawCommitmentBuilder};
use hotshot_example_types::{
    block_types::{TestBlockHeader, TestBlockPayload},
    dual_key::{dual_key_validator, switching_membership},
    node_types::TestTypesDualKey,
    state_types::TestInstanceState,
    storage_types::TestStorage,
};
use hotshot_types::{
    ValidatorConfig,
    consensus_pub_key::ConsensusPubKey,
    consensus_signature::{ConsensusPrivKey, ConsensusQc, ConsensusSignature},
    data::{EpochNumber, Leaf2, ViewNumber},
    epoch_membership::{EpochMembership, EpochMembershipCoordinator},
    message::{Proposal as SignedProposal, UpgradeLock},
    signer::Signer,
    simple_certificate::{
        SimpleCertificate, SuccessThreshold, TimeoutCertificate3, TimeoutEvidence,
    },
    simple_vote::{
        LockView, QuorumData2, SimpleVote, TimeoutData3, VersionedVoteData, Vote2Data, Voteable,
    },
    traits::{
        BlockPayload,
        block_contents::BlockHeader,
        signature_key::{SchemeId, SignatureKey},
    },
    vote::Certificate,
};
use versions::TIMEOUT_EPOCH_VERSION;

use crate::{
    cert_verifier::{CertVerifier, ValidCert, Verifiable, verify_signatures},
    helpers::test_timeout_epoch_lock,
    message::{Certificate1, Certificate2, Proposal, ProposalMessage, Vote2},
    proposal::{ProposalValidator, ValidationError},
    tests::common::utils::{TEST_DRB_RESULT, epoch_length},
    vote::CheckedAccumulator,
};

type Validator = ValidatorConfig<TestTypesDualKey>;
type Coordinator = EpochMembershipCoordinator<TestTypesDualKey>;
type Accumulator = CheckedAccumulator<TestTypesDualKey, Vote2<TestTypesDualKey>, SuccessThreshold>;
type Entry = <ConsensusPubKey as SignatureKey>::StakeTableEntry;

const SEED: [u8; 32] = [0; 32];
/// Five validators of equal stake: the success threshold, more than two
/// thirds of the stake, needs four of them.
const NUM_VALIDATORS: u64 = 5;
const EPOCH_HEIGHT: u64 = 10;
/// The first epoch, which names validators by their BLS keys.
const FIRST_EPOCH: EpochNumber = EpochNumber::new(1);
/// The epoch from which validators are named by their SLH-DSA and Ed448 key
/// pairs. Its stake table and DRB result are in memory from the start.
const SLH_DSA_EPOCH: EpochNumber = EpochNumber::new(2);
/// A block of [`SLH_DSA_EPOCH`] that is neither its root nor its last block,
/// and the view that certified it.
const PARENT_BLOCK: u64 = 12;
const PARENT_VIEW: ViewNumber = ViewNumber::new(12);
/// The last block of [`SLH_DSA_EPOCH`], and the view that certified it.
const LAST_BLOCK: u64 = 20;
const LAST_VIEW: ViewNumber = ViewNumber::new(20);
/// A validator in no stake table, whose Ed448 secret makes the bad halves.
const OUTSIDER: u64 = 20;
/// The validator whose signature may have a bad Ed448 half.
const ODD_ONE: usize = 1;
/// Longer than any validation here takes; a validation that waits on a
/// catchup never ends.
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(60);

/// All five validators vote. When [`ODD_ONE`]'s vote has a bad Ed448 half, the
/// certificate that forms leaves it out and passes the full check.
#[test]
fn accumulator_leaves_a_vote_with_a_bad_ed448_half_out_of_the_certificate() {
    let net = Network::new();

    let honest = net
        .certify(&[0, 1, 2, 3, 4], OddOne::Honest)
        .expect("honest votes form a certificate");
    net.assert_certificate_of(&honest, &[0, 1, 2, 3]);

    let cert = net
        .certify(&[0, 1, 2, 3, 4], OddOne::BadEd448Half)
        .expect("the four valid votes form a certificate");
    net.assert_certificate_of(&cert, &[0, 2, 3, 4]);
}

/// Four votes reach the threshold only if all of them count, so with
/// [`ODD_ONE`]'s vote having a bad Ed448 half they form no certificate.
#[test]
fn accumulator_forms_no_certificate_from_a_threshold_with_a_bad_ed448_half() {
    let net = Network::new();
    let voters = [0, 1, 2, 3];

    let honest = net
        .certify(&voters, OddOne::Honest)
        .expect("four honest votes form a certificate");
    net.assert_certificate_of(&honest, &voters);

    let cert = net.certify(&voters, OddOne::BadEd448Half);
    assert!(cert.is_none(), "{cert:?}");
}

/// A proposal of [`SLH_DSA_EPOCH`], signed by its leader, fails with the
/// justify QC error when one signature in its justify QC has a bad Ed448 half.
#[tokio::test]
async fn proposal_whose_justify_qc_has_a_bad_ed448_half_is_refused() {
    let net = Network::new();
    let proposal = |odd_one| {
        let justify_qc = net.cert1(PARENT_VIEW, PARENT_BLOCK, odd_one);
        proposal(PARENT_VIEW + 1, PARENT_BLOCK + 1, justify_qc)
    };

    net.validate(proposal(OddOne::Honest))
        .await
        .expect("the proposal with the honest justify QC is valid");

    let result = net.validate(proposal(OddOne::BadEd448Half)).await;
    assert!(
        matches!(result, Err(ValidationError::InvalidJustifyQc(_))),
        "expected InvalidJustifyQc, got {result:?}"
    );
}

/// The first proposal of the epoch after [`SLH_DSA_EPOCH`] fails with the
/// next-epoch justify QC error when one signature in the boundary block's
/// Cert2 has a bad Ed448 half.
#[tokio::test]
async fn epoch_change_proposal_whose_next_epoch_justify_qc_has_a_bad_ed448_half_is_refused() {
    let net = Network::new();
    net.load_epoch(SLH_DSA_EPOCH + 1);
    let justify_qc = net.cert1(LAST_VIEW, LAST_BLOCK, OddOne::Honest);
    let proposal = |odd_one| {
        let mut proposal = proposal(LAST_VIEW + 1, LAST_BLOCK + 1, justify_qc.clone());
        proposal.next_epoch_justify_qc = Some(net.cert2(LAST_VIEW, LAST_BLOCK, odd_one));
        proposal
    };

    net.validate(proposal(OddOne::Honest))
        .await
        .expect("the proposal with the honest boundary Cert2 is valid");

    let result = net.validate(proposal(OddOne::BadEd448Half)).await;
    assert!(
        matches!(result, Err(ValidationError::InvalidNextEpochJustifyQc(_))),
        "expected InvalidNextEpochJustifyQc, got {result:?}"
    );
}

/// A proposal that skips a view fails with the view-change evidence error
/// when one signature in its timeout certificate has a bad Ed448 half.
#[tokio::test]
async fn proposal_whose_timeout_certificate_has_a_bad_ed448_half_is_refused() {
    let net = Network::new();
    let justify_qc = net.cert1(PARENT_VIEW, PARENT_BLOCK, OddOne::Honest);
    let timed_out = PARENT_VIEW + 1;
    let proposal = |odd_one| {
        let mut proposal = proposal(timed_out + 1, PARENT_BLOCK + 1, justify_qc.clone());
        let tc = net.timeout_cert(timed_out, &justify_qc, odd_one);
        proposal.view_change_evidence = Some(TimeoutEvidence::V3(tc));
        proposal
    };

    net.validate(proposal(OddOne::Honest))
        .await
        .expect("the proposal with the honest timeout certificate is valid");

    let result = net.validate(proposal(OddOne::BadEd448Half)).await;
    assert!(
        matches!(result, Err(ValidationError::InvalidViewChangeEvidence(_))),
        "expected InvalidViewChangeEvidence, got {result:?}"
    );
}

/// A Cert2 of [`SLH_DSA_EPOCH`] with one bad Ed448 half is refused and counted
/// as invalid; the honest one is accepted after it.
#[tokio::test]
async fn cert_verifier_refuses_a_cert2_with_a_bad_ed448_half() {
    let net = Network::new();
    let bad = net.cert2(PARENT_VIEW, PARENT_BLOCK, OddOne::BadEd448Half);
    let honest = net.cert2(PARENT_VIEW, PARENT_BLOCK, OddOne::Honest);

    net.assert_verifier_refuses_then_accepts(bad, honest).await;
}

/// A Cert1 of [`SLH_DSA_EPOCH`] with one bad Ed448 half is refused and counted
/// as invalid; the honest one is accepted after it.
#[tokio::test]
async fn cert_verifier_refuses_a_cert1_with_a_bad_ed448_half() {
    let net = Network::new();
    let bad = net.cert1(PARENT_VIEW, PARENT_BLOCK, OddOne::BadEd448Half);
    let honest = net.cert1(PARENT_VIEW, PARENT_BLOCK, OddOne::Honest);

    net.assert_verifier_refuses_then_accepts(bad, honest).await;
}

/// What [`ODD_ONE`] signs with.
#[derive(Clone, Copy, Debug)]
enum OddOne {
    /// Its own keys.
    Honest,
    /// Its own SLH-DSA key, and the outsider's Ed448 key for the Ed448 half.
    BadEd448Half,
}

/// The validators and the memberships that every test reads.
struct Network {
    validators: Vec<Validator>,
    coordinator: Coordinator,
}

impl Network {
    /// [`NUM_VALIDATORS`] dual-key validators of equal stake, with each one's
    /// own SLH-DSA and Ed448 key pair registered.
    fn new() -> Self {
        let validators: Vec<_> = (0..NUM_VALIDATORS)
            .map(|index| dual_key_validator(SEED, index, U256::from(1), true))
            .collect();
        let membership = switching_membership(
            &validators,
            &validators,
            EPOCH_HEIGHT,
            FIRST_EPOCH,
            SLH_DSA_EPOCH,
        );
        let coordinator = EpochMembershipCoordinator::new(
            membership,
            NonZeroU64::new(EPOCH_HEIGHT).unwrap(),
            &TestStorage::<TestTypesDualKey>::default(),
        );
        let net = Self {
            validators,
            coordinator,
        };
        let scheme = net.membership(SLH_DSA_EPOCH).signature_scheme();
        assert_eq!(scheme, SchemeId::SlhDsa, "setup: an SLH-DSA epoch");
        net
    }

    /// Puts the stake table and DRB result of `epoch` in memory, as reaching
    /// its root would.
    fn load_epoch(&self, epoch: EpochNumber) {
        self.coordinator
            .membership()
            .register_epoch(epoch, TEST_DRB_RESULT);
    }

    fn membership(&self, epoch: EpochNumber) -> EpochMembership<TestTypesDualKey> {
        self.coordinator
            .membership_for_epoch(epoch)
            .expect("the epoch's stake table and DRB result are in memory")
    }

    fn entries(&self) -> Vec<Entry> {
        self.membership(SLH_DSA_EPOCH)
            .stake_table()
            .map(|peer| peer.stake_table_entry.clone())
            .collect()
    }

    /// Adds the votes of `voters` in order, and returns the first certificate
    /// that forms.
    fn certify(&self, voters: &[usize], odd_one: OddOne) -> Option<Certificate2<TestTypesDualKey>> {
        let mut accumulator = Accumulator::new(self.membership(SLH_DSA_EPOCH), upgrade_lock());
        voters
            .iter()
            .find_map(|&index| accumulator.add(self.vote(index, odd_one)))
    }

    /// Validator `index`'s vote on block [`PARENT_BLOCK`], as its signer makes
    /// it, with a bad Ed448 half if it is [`ODD_ONE`] and `odd_one` says so.
    fn vote(&self, index: usize, odd_one: OddOne) -> Vote2<TestTypesDualKey> {
        let validator = &self.validators[index];
        let signer = Signer::new(validator.private_key.clone(), self.coordinator.clone());
        let mut vote = SimpleVote::create_signed_vote(
            vote2_data(PARENT_BLOCK),
            PARENT_VIEW,
            &signer,
            &upgrade_lock(),
        )
        .expect("a dual-key validator signs in an SLH-DSA epoch");
        assert_eq!(vote.signature.0, slh_dsa_key(validator), "setup");
        if matches!(odd_one, OddOne::BadEd448Half) && index == ODD_ONE {
            let commitment = commitment(vote.data.clone(), PARENT_VIEW);
            vote.signature.1 = bad_ed448_half(validator, commitment.as_ref());
        }
        vote
    }

    /// `cert` is a certificate of [`SLH_DSA_EPOCH`] signed by `signers`, which
    /// passes the full check against the epoch's stake table.
    fn assert_certificate_of(&self, cert: &Certificate2<TestTypesDualKey>, signers: &[usize]) {
        let entries = self.entries();
        let qc = cert.signatures.as_ref().expect("signatures");
        assert!(matches!(qc, ConsensusQc::SlhDsa(_)), "{qc:?}");

        let expected: Vec<_> = entries
            .iter()
            .map(|entry| {
                signers
                    .iter()
                    .any(|&index| self.key(index) == entry.stake_key)
            })
            .collect();
        let bits: Vec<_> = qc.signer_bits().iter().map(|bit| *bit).collect();
        assert_eq!(bits, expected, "signer bits");

        let threshold = self.membership(SLH_DSA_EPOCH).success_threshold();
        verify_signatures(cert, &entries, threshold, &upgrade_lock())
            .expect("the certificate passes the full check");
    }

    /// Submits `bad`, which must be refused and counted as invalid, then
    /// `honest`, from another sender, which must be accepted.
    async fn assert_verifier_refuses_then_accepts<C>(&self, bad: C, honest: C)
    where
        C: Verifiable<TestTypesDualKey, Output = C> + Clone + Debug + PartialEq + Send + 'static,
    {
        let mut verifier =
            CertVerifier::<TestTypesDualKey, C>::new(self.coordinator.clone(), upgrade_lock());

        assert!(verifier.verify(self.key(0), bad).is_none());
        let refused = verifier.next().await.map(ValidCert::into_cert);
        assert!(refused.is_none(), "accepted: {refused:?}");
        assert_eq!(verifier.num_invalid_certs(), 1);

        assert!(verifier.verify(self.key(2), honest.clone()).is_none());
        let accepted = verifier.next().await.map(ValidCert::into_cert);
        assert_eq!(accepted, Some(honest));
        assert_eq!(verifier.num_invalid_certs(), 1);
    }

    /// Signs `proposal` as the leader of its view and epoch does, and validates
    /// it.
    async fn validate(&self, proposal: Proposal<TestTypesDualKey>) -> Result<(), ValidationError> {
        let mut validator = ProposalValidator::new(
            self.coordinator.clone(),
            epoch_length(EPOCH_HEIGHT),
            upgrade_lock(),
            None,
        );
        validator.validate(ProposalMessage::unchecked(self.signed_by_leader(proposal)));
        tokio::time::timeout(VALIDATION_TIMEOUT, validator.next())
            .await
            .expect("validation waits on no catchup")
            .expect("a validation result")
            .map(|_| ())
    }

    fn signed_by_leader(
        &self,
        proposal: Proposal<TestTypesDualKey>,
    ) -> SignedProposal<TestTypesDualKey, Proposal<TestTypesDualKey>> {
        let leader = self
            .membership(proposal.epoch)
            .leader(proposal.view_number)
            .expect("a leader");
        let index = (0..self.validators.len())
            .find(|&index| self.key(index) == leader)
            .expect("the leader is a validator, named by its SLH-DSA and Ed448 keys");
        let leaf: Leaf2<TestTypesDualKey> = proposal.clone().into();
        SignedProposal {
            signature: self.signature(index, leaf.commit().as_ref(), OddOne::Honest),
            data: proposal,
            _pd: PhantomData,
        }
    }

    fn cert1(
        &self,
        view: ViewNumber,
        block: u64,
        odd_one: OddOne,
    ) -> Certificate1<TestTypesDualKey> {
        self.certificate(quorum_data(block), view, odd_one)
    }

    fn cert2(
        &self,
        view: ViewNumber,
        block: u64,
        odd_one: OddOne,
    ) -> Certificate2<TestTypesDualKey> {
        self.certificate(vote2_data(block), view, odd_one)
    }

    /// A certificate of [`SLH_DSA_EPOCH`] on `data` at `view`, signed by every
    /// validator.
    fn certificate<D>(
        &self,
        data: D,
        view: ViewNumber,
        odd_one: OddOne,
    ) -> SimpleCertificate<TestTypesDualKey, D, SuccessThreshold>
    where
        D: Voteable<TestTypesDualKey> + 'static,
        SimpleCertificate<TestTypesDualKey, D, SuccessThreshold>:
            Certificate<TestTypesDualKey, D, Voteable = D>,
    {
        let commitment = commitment(data.clone(), view);
        let entries = self.entries();
        let signatures: BTreeMap<_, _> = self
            .signatures(commitment.as_ref(), odd_one)
            .into_iter()
            .map(|(key, signature)| (index_in(&entries, &key), signature))
            .collect();
        let threshold = self.membership(SLH_DSA_EPOCH).success_threshold();
        let params = ConsensusPubKey::public_parameter(&entries, threshold);
        let qc = ConsensusPubKey::assemble(&params, &signatures).expect("every validator signed");
        <SimpleCertificate<TestTypesDualKey, D, SuccessThreshold> as Certificate<
            TestTypesDualKey,
            D,
        >>::create_signed_certificate(commitment, data, qc, view)
    }

    /// A timeout certificate of [`SLH_DSA_EPOCH`] for `view`, signed by every
    /// validator, all of them locked on `lock`.
    fn timeout_cert(
        &self,
        view: ViewNumber,
        lock: &Certificate1<TestTypesDualKey>,
        odd_one: OddOne,
    ) -> TimeoutCertificate3<TestTypesDualKey> {
        let lock_view = Some(LockView::of(lock));
        let data = TimeoutData3 {
            view,
            epoch: SLH_DSA_EPOCH,
            lock: lock_view,
        };
        let commitment = commitment(data, view);
        let votes = self
            .signatures(commitment.as_ref(), odd_one)
            .into_iter()
            .map(|(key, signature)| (lock_view, key, signature));
        TimeoutCertificate3::assemble(
            view,
            SLH_DSA_EPOCH,
            &self.entries(),
            votes,
            Some(lock.clone()),
        )
        .expect("every validator signed")
    }

    /// Each validator's key with its signature of `data`.
    fn signatures(
        &self,
        data: &[u8],
        odd_one: OddOne,
    ) -> Vec<(ConsensusPubKey, ConsensusSignature)> {
        (0..self.validators.len())
            .map(|index| (self.key(index), self.signature(index, data, odd_one)))
            .collect()
    }

    /// Validator `index`'s signature of `data` in an SLH-DSA epoch, with a bad
    /// Ed448 half if it is [`ODD_ONE`] and `odd_one` says so.
    fn signature(&self, index: usize, data: &[u8], odd_one: OddOne) -> ConsensusSignature {
        let validator = &self.validators[index];
        match odd_one {
            OddOne::BadEd448Half if index == ODD_ONE => bad_ed448_half(validator, data),
            _ => ConsensusPubKey::sign(&validator.private_key, data, SchemeId::SlhDsa)
                .expect("a dual-key validator signs with SLH-DSA and Ed448"),
        }
    }

    /// The key that names validator `index` in [`SLH_DSA_EPOCH`].
    fn key(&self, index: usize) -> ConsensusPubKey {
        slh_dsa_key(&self.validators[index])
    }
}

/// `validator`'s hybrid signature of `data` with the outsider's Ed448 secret
/// making the Ed448 half. Both halves sign the labelled `data` validly, so only
/// the Ed448 key is wrong.
fn bad_ed448_half(validator: &Validator, data: &[u8]) -> ConsensusSignature {
    let forged = ConsensusPrivKey::new(
        validator.private_key.bls().clone(),
        validator.private_key.slh_dsa().cloned(),
    )
    .with_ed448(outsider().private_key.ed448().cloned());
    let signature = ConsensusPubKey::sign(&forged, data, SchemeId::SlhDsa)
        .expect("the forged key holds an SLH-DSA and an Ed448 secret");
    let forged_pair = ConsensusPubKey::from_private_for(&forged, SchemeId::SlhDsa)
        .expect("the forged key holds an SLH-DSA and an Ed448 secret");
    assert!(
        forged_pair.validate(&signature, data),
        "setup: both halves verify under the validator's SLH-DSA key and the outsider's Ed448 key"
    );
    signature
}

/// A proposal at `view` of block `block`, in the epoch the block falls in,
/// extending `justify_qc`.
fn proposal(
    view: ViewNumber,
    block: u64,
    justify_qc: Certificate1<TestTypesDualKey>,
) -> Proposal<TestTypesDualKey> {
    Proposal {
        block_header: header(block),
        view_number: view,
        epoch: epoch_length(EPOCH_HEIGHT).epoch_of(block),
        justify_qc,
        next_epoch_justify_qc: None,
        upgrade_certificate: None,
        view_change_evidence: None,
        next_drb_result: None,
        state_cert: None,
    }
}

/// The header of an empty block `block`.
fn header(block: u64) -> TestBlockHeader {
    let (payload, metadata) = <TestBlockPayload as BlockPayload<TestTypesDualKey>>::empty();
    let genesis = <TestBlockHeader as BlockHeader<TestTypesDualKey>>::genesis(
        &TestInstanceState::default(),
        payload,
        &metadata,
        TIMEOUT_EPOCH_VERSION,
    );
    TestBlockHeader {
        block_number: block,
        ..genesis
    }
}

fn quorum_data(block: u64) -> QuorumData2<TestTypesDualKey> {
    QuorumData2 {
        leaf_commit: leaf_commit(block),
        epoch: Some(epoch_length(EPOCH_HEIGHT).epoch_of(block)),
        block_number: Some(block),
    }
}

fn vote2_data(block: u64) -> Vote2Data<TestTypesDualKey> {
    Vote2Data {
        leaf_commit: leaf_commit(block),
        epoch: epoch_length(EPOCH_HEIGHT).epoch_of(block),
        block_number: block,
    }
}

/// A stand-in for the commitment of the leaf of block `block`.
fn leaf_commit(block: u64) -> Commitment<Leaf2<TestTypesDualKey>> {
    RawCommitmentBuilder::new("leaf").u64(block).finalize()
}

/// What a vote on `data` at `view` signs.
fn commitment<D: Voteable<TestTypesDualKey> + 'static>(
    data: D,
    view: ViewNumber,
) -> Commitment<VersionedVoteData<TestTypesDualKey, D>> {
    VersionedVoteData::new(data, view, &upgrade_lock())
        .expect("versioned vote data")
        .commit()
}

/// The lock of a version whose timeout certificates bind their epoch.
fn upgrade_lock() -> UpgradeLock<TestTypesDualKey> {
    test_timeout_epoch_lock()
}

fn index_in(entries: &[Entry], key: &ConsensusPubKey) -> usize {
    entries
        .iter()
        .position(|entry| entry.stake_key == *key)
        .expect("the signer is in the stake table")
}

fn slh_dsa_key(validator: &Validator) -> ConsensusPubKey {
    ConsensusPubKey::from_private_for(&validator.private_key, SchemeId::SlhDsa)
        .expect("a dual-key validator holds an SLH-DSA and an Ed448 secret")
}

fn outsider() -> Validator {
    dual_key_validator(SEED, OUTSIDER, U256::from(1), true)
}
