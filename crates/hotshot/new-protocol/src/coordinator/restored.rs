use committable::Committable;
use consensus_api::discovery::SignedServiceRecord;
use hotshot_types::{
    data::{Leaf2, QuorumProposalWrapper, VidCommitment2, ViewNumber},
    epoch::EpochLength,
    epoch_membership::EpochMembershipCoordinator,
    initializer::HotShotInitializer,
    message::Proposal as SignedProposal,
    simple_certificate::LightClientStateUpdateCertificateV2,
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
};
use tracing::warn;

use crate::{
    message::{Certificate1, Certificate2, Proposal},
    proposal::{MalformedProposal, well_formed},
};

/// Restored proposals the node keeps but does not serve.
pub type Unserved<T> = Vec<Proposal<T>>;

/// What a node kept of its consensus state from before a restart.
///
/// The anchor leaf and its state come from the [`HotShotInitializer`]; this is everything else
/// the coordinator resumes from.
pub struct Restored<T: NodeType> {
    /// Undecided proposals with their leaders' signatures, which the node serves to peers
    /// fetching them, as one fetching an epoch's boundary block for a re-vote.
    pub proposals: Vec<SignedProposal<T, Proposal<T>>>,

    /// Undecided proposals the node keeps but does not serve, since a peer would refuse them.
    pub unservable: Vec<Proposal<T>>,

    /// The latest lock, which can be newer than the anchor's certificate.
    pub locked_qc: Option<Certificate1<T>>,

    /// The locks persisted before [`Self::locked_qc`] and after the anchor's certificate,
    /// earliest first.
    ///
    /// Under [`PayloadMode::StoredRecovering`](crate::consensus::PayloadMode::StoredRecovering)
    /// a node falls back to the latest of them whose block's payload a store acknowledged, so
    /// it must hold every such lock.
    pub earlier_locks: Vec<Certificate1<T>>,

    /// The own certificate of the last block of an epoch, which a re-vote and the next epoch's
    /// first block name.
    pub boundary_qc: Option<Certificate1<T>>,

    /// The anchor's `Certificate2`.
    pub anchor_cert2: Option<Certificate2<T>>,

    /// The view the node stopped in.
    pub start_view: ViewNumber,

    /// The last view the node voted or proposed in.
    pub acted_view: ViewNumber,

    /// The state certificate of the latest decided epoch root.
    pub state_cert: Option<LightClientStateUpdateCertificateV2<T>>,

    /// The payloads a store acknowledged holding, by the view and commitment of their block.
    ///
    /// Under a stored [`PayloadMode`](crate::consensus::PayloadMode) these are the payloads the
    /// node counts as reconstructed and stored after a restart.
    pub stored_payloads: Vec<(ViewNumber, VidCommitment2)>,

    /// The validators' records of their API services, of the epochs records are kept for.
    pub service_records: Vec<SignedServiceRecord<T>>,
}

impl<T: NodeType> Restored<T> {
    /// What `initializer` and the certificates a node stores next to it hold.
    pub fn from_initializer(
        initializer: &HotShotInitializer<T>,
        membership: &EpochMembershipCoordinator<T>,
        locked_qc: Option<Certificate1<T>>,
        boundary_qc: Option<Certificate1<T>>,
        anchor_cert2: Option<Certificate2<T>>,
    ) -> Self {
        let (proposals, unservable) = Self::split_servable(
            membership,
            initializer
                .saved_proposals()
                .values()
                .map(|p| restored_proposal(p, anchor_cert2.as_ref(), membership.epoch_length())),
        );
        Self {
            proposals,
            unservable,
            locked_qc,
            earlier_locks: Vec::new(),
            boundary_qc,
            anchor_cert2,
            start_view: initializer.start_view(),
            acted_view: initializer.last_actioned_view(),
            state_cert: initializer.state_cert().cloned(),
            stored_payloads: Vec::new(),
            service_records: Vec::new(),
        }
    }

    /// `proposals` split into those a peer fetching them accepts, for [`Self::proposals`], and
    /// the others, for [`Self::unservable`].
    pub fn split_servable(
        membership: &EpochMembershipCoordinator<T>,
        proposals: impl IntoIterator<Item = SignedProposal<T, Proposal<T>>>,
    ) -> (Vec<SignedProposal<T, Proposal<T>>>, Unserved<T>) {
        let (servable, unservable): (Vec<_>, Vec<_>) =
            proposals
                .into_iter()
                .partition(|p| match servable(membership, p) {
                    Ok(()) => true,
                    Err(err) => {
                        warn!(view = %p.data.view_number, %err, "not serving stored proposal");
                        false
                    },
                });
        (servable, unservable.into_iter().map(|p| p.data).collect())
    }

    /// Every restored proposal, served or not.
    pub(crate) fn all_proposals(&self) -> impl Iterator<Item = &Proposal<T>> {
        self.proposals
            .iter()
            .map(|p| &p.data)
            .chain(&self.unservable)
    }
}

/// A stored proposal as it was before it was stored, as far as it can be
/// rebuilt.
///
/// The stored form has no field for `next_epoch_justify_qc`, the Cert2 of
/// the block before that the first block of an epoch carries. `anchor_cert2`
/// is that certificate when the anchor is that block. The leader signs the
/// leaf commitment, which does not cover the field, so the proposal need not
/// get back the very certificate it came with.
fn restored_proposal<T: NodeType>(
    stored: &SignedProposal<T, QuorumProposalWrapper<T>>,
    anchor_cert2: Option<&Certificate2<T>>,
    epoch_length: EpochLength,
) -> SignedProposal<T, Proposal<T>> {
    let mut data = Proposal::from(stored.data.clone());
    data.next_epoch_justify_qc = anchor_cert2
        .filter(|cert2| {
            epoch_length.position(cert2.data.block_number).is_last()
                && cert2.data.leaf_commit == data.justify_qc.data.leaf_commit
        })
        .cloned();
    SignedProposal {
        data,
        signature: stored.signature.clone(),
        _pd: std::marker::PhantomData,
    }
}

/// Whether a peer fetching `proposal` accepts it, short of verifying its
/// certificates: those were verified before it was stored.
///
/// A peer drops its request on the first answer, so one it refuses costs it
/// the proposal until it asks again.
fn servable<T: NodeType>(
    membership: &EpochMembershipCoordinator<T>,
    proposal: &SignedProposal<T, Proposal<T>>,
) -> Result<(), Unservable> {
    well_formed(&proposal.data, membership.epoch_length())?;
    if !is_signed_by_leader(membership, proposal) {
        return Err(Unservable::NotLeaderSigned);
    }
    Ok(())
}

/// Reason a stored proposal is not [served](servable) to peers.
#[derive(Debug, thiserror::Error)]
enum Unservable {
    /// A first block of an epoch restored without `next_epoch_justify_qc`:
    /// see [`restored_proposal`].
    #[error(transparent)]
    Malformed(#[from] MalformedProposal),

    /// A row written before the leader's signature was stored, or one whose
    /// leader is not known yet.
    #[error("not signed by the leader of its view")]
    NotLeaderSigned,
}

/// Whether `proposal` carries the signature of its view's leader, as a peer
/// fetching it requires.
///
/// Also false while the leader of its epoch is not known: only a verified
/// copy is served.
fn is_signed_by_leader<T: NodeType>(
    membership: &EpochMembershipCoordinator<T>,
    proposal: &SignedProposal<T, Proposal<T>>,
) -> bool {
    let leader = membership
        .leader_snapshot(proposal.data.epoch)
        .and_then(|epoch| epoch.leader(proposal.data.view_number).ok());
    let leaf: Leaf2<T> = proposal.data.clone().into();
    leader.is_some_and(|leader| leader.validate(&proposal.signature, leaf.commit().as_ref()))
}
