use std::{any::type_name, mem};

use committable::{Commitment, Committable};
use hotshot_types::{
    epoch_membership::EpochMembership,
    message::UpgradeLock,
    simple_certificate::{SimpleCertificate, Threshold},
    simple_vote::{HasEpoch, VersionedVoteData},
    stake_table::StakeTableEntries,
    traits::{
        node_implementation::NodeType,
        signature_key::{SignatureKey, StakeTableEntryType},
    },
    vote::{Certificate, HasViewNumber, Vote, VoteAccumulator},
};
use hotshot_utils::anytrace;
use tracing::{error, info, warn};

use crate::cert_verifier::verify_signatures;

/// The certificate formed from votes of type `V` under threshold `Th`.
pub type Cert<T, V, Th> = SimpleCertificate<T, <V as Vote<T>>::Commitment, Th>;

/// A [`VoteAccumulator`] that validates certificates before emitting them.
///
/// Votes are accumulated without checking their signatures. If the resulting
/// certificate is invalid, or the votes do not assemble into one, votes with
/// invalid signatures are discarded, the remaining ones are accumulated again,
/// and every subsequent vote is verified before it is accumulated.
pub struct CheckedAccumulator<T, V, Th>
where
    T: NodeType,
    V: Vote<T>,
    Th: Threshold<T>,
    Cert<T, V, Th>: Certificate<T, V::Commitment, Voteable = V::Commitment> + HasEpoch,
{
    accumulator: VoteAccumulator<T, V, Cert<T, V, Th>>,

    /// Votes accumulated so far, kept for recovery from an invalid certificate.
    votes: Vec<V>,

    /// Verify votes before accumulating them?
    ///
    /// Set after an invalid certificate.
    verify_votes: bool,

    membership: EpochMembership<T>,

    upgrade_lock: UpgradeLock<T>,
}

impl<T, V, Th> CheckedAccumulator<T, V, Th>
where
    T: NodeType,
    V: Vote<T>,
    V::Commitment: 'static,
    Th: Threshold<T>,
    Cert<T, V, Th>: Certificate<T, V::Commitment, Voteable = V::Commitment> + HasEpoch,
{
    pub fn new(membership: EpochMembership<T>, lock: UpgradeLock<T>) -> Self {
        Self {
            accumulator: VoteAccumulator::new(lock.clone()),
            votes: Vec::new(),
            verify_votes: false,
            membership,
            upgrade_lock: lock,
        }
    }

    /// Accumulate a vote.
    ///
    /// Returns a valid certificate once enough votes have been collected.
    pub fn add(&mut self, vote: V) -> Option<Cert<T, V, Th>> {
        if self.verify_votes {
            if !self.is_valid_vote(&vote) {
                return None;
            }
            return self.accumulate_checked(&vote);
        }

        let cert = match self.accumulator.accumulate(&vote, self.membership.clone()) {
            None => {
                self.votes.push(vote);
                return None;
            },
            Some(Ok(cert)) => cert,
            Some(Err(err)) => {
                warn!(view = %vote.view_number(), %err, "votes do not assemble into a certificate");
                self.votes.push(vote);
                return self.recover();
            },
        };

        match self.validate(&cert) {
            Ok(()) => {
                info!(view = %cert.view_number(), cert = type_name::<Cert<T, V, Th>>(), "certificate formed");
                Some(cert)
            },
            Err(err) => {
                warn!(view = %cert.view_number(), %err, "invalid certificate formed");
                self.votes.push(vote);
                self.recover()
            },
        }
    }

    /// The fewest votes that could reach the threshold.
    ///
    /// A vote carries at most the largest stake in the table, so fewer than
    /// this many can never certify anything. Clamped to the size of that same
    /// table: the quotient stays below it only while the threshold and the
    /// stake table come from one snapshot, and the caller sizes an allocation
    /// with the result.
    pub fn min_votes(&self) -> usize {
        let table = Cert::<T, V, Th>::stake_table(&self.membership);
        let largest = table
            .0
            .iter()
            .map(|peer| peer.stake_table_entry.stake())
            .max()
            .unwrap_or_default();
        if largest.is_zero() {
            return 1;
        }
        let nodes = table.0.len().max(1);
        let votes = Cert::<T, V, Th>::threshold(&self.membership).div_ceil(largest);
        usize::try_from(votes).unwrap_or(nodes).clamp(1, nodes)
    }

    /// Discard votes with invalid signatures and accumulate the rest again.
    fn recover(&mut self) -> Option<Cert<T, V, Th>> {
        self.verify_votes = true;
        self.accumulator.clear();
        for vote in mem::take(&mut self.votes) {
            if !self.is_valid_vote(&vote) {
                continue;
            }
            if let Some(cert) = self.accumulate_checked(&vote) {
                return Some(cert);
            }
        }
        None
    }

    /// Accumulate a vote whose signature has been checked.
    fn accumulate_checked(&mut self, vote: &V) -> Option<Cert<T, V, Th>> {
        match self.accumulator.accumulate(vote, self.membership.clone())? {
            Ok(cert) => {
                debug_assert!(self.validate(&cert).is_ok());
                info!(view = %cert.view_number(), cert = type_name::<Cert<T, V, Th>>(), "certificate formed");
                Some(cert)
            },
            Err(err) => {
                error!(view = %vote.view_number(), %err, "checked votes do not assemble into a certificate");
                None
            },
        }
    }

    /// Check the certificate's aggregate signature against the stake table.
    fn validate(&self, cert: &Cert<T, V, Th>) -> anytrace::Result<()> {
        let table = StakeTableEntries::from(Cert::<T, V, Th>::stake_table(&self.membership));
        let thresh = Cert::<T, V, Th>::threshold(&self.membership);
        verify_signatures(cert, &table.0, thresh, &self.upgrade_lock)
    }

    /// Check the vote's signature.
    fn is_valid_vote(&self, vote: &V) -> bool {
        let Some(commit) = vote_commitment(vote, &self.upgrade_lock) else {
            return false;
        };
        let valid = vote
            .signing_key()
            .validate(&vote.signature(), commit.as_ref());
        if !valid {
            warn!(
                view = %vote.view_number(),
                cert = type_name::<Cert<T, V, Th>>(),
                signer = %vote.signing_key(),
                "invalid vote"
            );
        }
        valid
    }
}

/// The commitment `vote` signs under `upgrade_lock`, or `None` with a warning when it cannot be
/// built.
pub(crate) fn vote_commitment<T: NodeType, V: Vote<T>>(
    vote: &V,
    upgrade_lock: &UpgradeLock<T>,
) -> Option<Commitment<VersionedVoteData<T, V::Commitment>>> {
    match VersionedVoteData::new(vote.date().clone(), vote.view_number(), upgrade_lock) {
        Ok(data) => Some(data.commit()),
        Err(err) => {
            warn!(%err, "failed to generate versioned vote data");
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::{
        data::{EpochNumber, ViewNumber},
        epoch_membership::EpochMembership,
        signature_key::BLSPubKey,
        simple_certificate::SuccessThreshold,
        simple_vote::{SimpleVote, Vote2Data},
        traits::signature_key::{SignatureKey, StakeTableEntryType},
        vote::{Certificate, Vote},
    };

    use super::{Cert, CheckedAccumulator};
    use crate::{
        helpers::test_upgrade_lock,
        message::Vote2,
        tests::common::{signing::test_signer, utils::mock_membership},
    };

    type Accumulator = CheckedAccumulator<TestTypes, Vote2<TestTypes>, SuccessThreshold>;
    type Certificate2 = Cert<TestTypes, Vote2<TestTypes>, SuccessThreshold>;

    /// The success threshold of the ten members of [`mock_membership`], so the last of this many
    /// votes forms the certificate.
    const SIGNERS: u64 = 7;

    /// A scheme that does not aggregate pairs the n-th signature of a certificate with its n-th
    /// signer, so the order has to come from the stake table and not from the network.
    #[tokio::test]
    async fn votes_form_the_same_certificate_in_any_arrival_order() {
        let in_order = certify((0..SIGNERS).map(vote));
        let reversed = certify((0..SIGNERS).rev().map(vote));

        assert_eq!(in_order, reversed);
    }

    #[tokio::test]
    async fn each_signature_is_kept_under_the_index_of_its_signer() {
        let mut accumulator = Accumulator::new(membership(), test_upgrade_lock());
        for node in (0..SIGNERS).rev() {
            accumulator.add(vote(node));
        }

        let table = Certificate2::stake_table(&membership()).0;
        let (commitment, signatures) = accumulator.accumulator.signers.iter().next().unwrap();
        assert_eq!(signatures.len(), SIGNERS as usize);
        for (index, signature) in signatures {
            let signer = table[*index].stake_table_entry.public_key();
            assert!(signer.validate(signature, commitment.as_ref()));
        }
    }

    /// BLS assembles any signatures of enough signers, so the failure is staged with a signer
    /// outside the stake table. A scheme that checks signatures as it assembles them fails
    /// this way for a vote with a bad signature.
    #[tokio::test]
    async fn votes_that_do_not_assemble_are_checked_and_accumulated_again() {
        let mut accumulator = Accumulator::new(membership(), test_upgrade_lock());
        assert!(accumulator.add(vote(0)).is_none());
        let outside = Certificate2::stake_table(&membership()).0.len();
        let signatures = accumulator.accumulator.signers.values_mut().next().unwrap();
        signatures.insert(outside, vote(0).signature());

        let cert = (1..SIGNERS)
            .find_map(|node| accumulator.add(vote(node)))
            .expect("the votes are accumulated again once they fail to assemble");

        accumulator.validate(&cert).unwrap();
        assert!(accumulator.verify_votes);
    }

    fn certify(votes: impl Iterator<Item = Vote2<TestTypes>>) -> Certificate2 {
        let mut accumulator = Accumulator::new(membership(), test_upgrade_lock());
        votes
            .filter_map(|vote| accumulator.add(vote))
            .next()
            .expect("the votes reach the threshold")
    }

    fn vote(node: u64) -> Vote2<TestTypes> {
        let (_, private_key) = BLSPubKey::generated_from_seed_indexed([0; 32], node);
        let data = Vote2Data {
            leaf_commit: committable::RawCommitmentBuilder::new("FakeLeaf").finalize(),
            epoch: EpochNumber::genesis(),
            block_number: 1,
        };
        let view = ViewNumber::new(1);
        SimpleVote::create_signed_vote(data, view, &test_signer(&private_key), &test_upgrade_lock())
            .unwrap()
    }

    fn membership() -> EpochMembership<TestTypes> {
        mock_membership()
            .membership_for_epoch(EpochNumber::genesis())
            .unwrap()
    }
}
