use std::sync::Arc;

use crate::{
    data::ViewNumber,
    event::LeafInfo,
    message::Proposal as SignedProposal,
    new_protocol::Proposal,
    simple_certificate::{SimpleCertificate, SuccessThreshold},
    simple_vote::{QuorumData2, Vote2Data},
    traits::node_implementation::NodeType,
};

/// What the coordinator reports to the node.
#[derive(Clone, Debug)]
pub enum CoordinatorEvent<TYPES: NodeType> {
    NewDecide {
        leaf_infos: Vec<LeafInfo<TYPES>>,
        /// Certificate1 that certifies the most recent (first) leaf in the chain.
        /// Each older leaf's cert1 is the next leaf's `justify_qc`.
        cert1: SimpleCertificate<TYPES, QuorumData2<TYPES>, SuccessThreshold>,
        /// Cert2 which finalizes the most recent leaf in the chain
        cert2: Option<SimpleCertificate<TYPES, Vote2Data<TYPES>, SuccessThreshold>>,
    },
    QuorumProposal {
        proposal: Box<SignedProposal<TYPES, Proposal<TYPES>>>,
        sender: TYPES::SignatureKey,
    },
    ExternalMessageReceived {
        /// The keys the node's peer map binds to the message's transport source: who sent it,
        /// under every key the node knows for it. The key the message names is not checked.
        source_keys: Vec<TYPES::SignatureKey>,
        data: Vec<u8>,
    },
    /// Emitted when a node has reconstructed a block payload from VID shares.
    /// A payload obtained before its view decides rides along in `NewDecide`;
    /// this lets downstream consumers (e.g. the query service) fill in a
    /// payload that was still missing when the view decided.
    BlockPayloadReconstructed {
        view: ViewNumber,
        header: TYPES::BlockHeader,
        payload: Arc<TYPES::BlockPayload>,
    },
    /// Emitted when a node obtains a cert2 over a leaf it already decided,
    /// usually as an ancestor of a later leaf and so with no cert2 of its
    /// own. `NewDecide` carries the cert2 that decides its newest leaf; this
    /// lets downstream consumers (e.g. the query service) store one that came
    /// after the decide.
    LateCertificate2 {
        cert2: SimpleCertificate<TYPES, Vote2Data<TYPES>, SuccessThreshold>,
    },
}

impl<TYPES: NodeType> std::fmt::Display for CoordinatorEvent<TYPES> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewDecide { leaf_infos, .. } => {
                let view = leaf_infos
                    .first()
                    .map(|info| *info.leaf.view_number())
                    .unwrap_or_default();
                write!(f, "NewDecide: view={view}")
            },
            Self::QuorumProposal { proposal, .. } => {
                write!(
                    f,
                    "QuorumProposal: view={} epoch={}",
                    proposal.data.view_number, proposal.data.epoch
                )
            },
            Self::ExternalMessageReceived { .. } => {
                write!(f, "ExternalMessageReceived")
            },
            Self::BlockPayloadReconstructed { view, .. } => {
                write!(f, "BlockPayloadReconstructed: view={view}")
            },
            Self::LateCertificate2 { cert2 } => {
                write!(
                    f,
                    "LateCertificate2: view={} block={}",
                    cert2.view_number, cert2.data.block_number
                )
            },
        }
    }
}
