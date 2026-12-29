//! Which messages carry a certificate in digest form.
//!
//! No peer sends one: a node strips the signatures only of what it stores for queries.

use hotshot_types::{data::digest_form::HasDigestForm, traits::node_implementation::NodeType};

use super::{
    CatchupEvidence, ConsensusMessage, EpochChangeMessage, Message, MessageType,
    ProposalFetchMessage, ReVote, TimeoutVoteMessage, TimeoutVoteMessage3,
    certificate::{CertificateFetchMessage, EpochRootCertificate1, FetchedCertificate},
};

impl<T: NodeType, S> HasDigestForm for Message<T, S> {
    fn has_digest_form(&self) -> bool {
        match &self.message_type {
            MessageType::Consensus(message) => message.has_digest_form(),
            MessageType::ProposalFetch(ProposalFetchMessage::Response(proposal)) => {
                proposal.data.has_digest_form()
            },
            MessageType::CertificateFetch(CertificateFetchMessage::Response(certificate)) => {
                certificate.has_digest_form()
            },
            // External bytes are not decoded here. What reads them checks what it accepts.
            MessageType::External(_)
            | MessageType::Block(_)
            | MessageType::PayloadFetch(_)
            | MessageType::ProposalFetch(ProposalFetchMessage::Request(_))
            | MessageType::CertificateFetch(
                CertificateFetchMessage::Hint(_) | CertificateFetchMessage::Request(_),
            ) => false,
        }
    }
}

impl<T: NodeType, S> HasDigestForm for ConsensusMessage<T, S> {
    fn has_digest_form(&self) -> bool {
        match self {
            Self::Proposal(message) => message.proposal.data.has_digest_form(),
            Self::Certificate1(certificate, _) | Self::HighQc(certificate) => {
                certificate.has_digest_form()
            },
            Self::Certificate2(certificate, _) => certificate.has_digest_form(),
            Self::TimeoutVote(message) => message.has_digest_form(),
            Self::TimeoutCertificate(certificate) => certificate.has_digest_form(),
            Self::EpochChange(message) => message.has_digest_form(),
            Self::TimeoutVote3(message) => message.has_digest_form(),
            Self::TimeoutCertificate3(certificate) => certificate.has_digest_form(),
            Self::ReVote(message) => message.revote.has_digest_form(),
            Self::Vote1(_)
            | Self::Vote2(_)
            | Self::VidShareFragment(_)
            | Self::VidShareBroadcast(_)
            | Self::UpgradeProposal(_)
            | Self::UpgradeVote(_) => false,
        }
    }
}

impl<T: NodeType, S> HasDigestForm for EpochChangeMessage<T, S> {
    fn has_digest_form(&self) -> bool {
        let Self {
            cert1,
            cert2,
            proposal,
            _marker,
        } = self;
        cert1.has_digest_form() || cert2.has_digest_form() || proposal.has_digest_form()
    }
}

impl<T: NodeType> HasDigestForm for TimeoutVoteMessage<T> {
    fn has_digest_form(&self) -> bool {
        let Self { vote: _, evidence } = self;
        evidence.has_digest_form()
    }
}

impl<T: NodeType> HasDigestForm for TimeoutVoteMessage3<T> {
    fn has_digest_form(&self) -> bool {
        let Self {
            signer: _,
            signature: _,
            view: _,
            epoch: _,
            lock,
            evidence,
        } = self;
        lock.has_digest_form() || evidence.has_digest_form()
    }
}

impl<T: NodeType> HasDigestForm for CatchupEvidence<T> {
    fn has_digest_form(&self) -> bool {
        match self {
            Self::Qc(certificate) => certificate.has_digest_form(),
            Self::Tc(certificate) => certificate.has_digest_form(),
            Self::Tc3(certificate) => certificate.has_digest_form(),
        }
    }
}

impl<T: NodeType> HasDigestForm for ReVote<T> {
    fn has_digest_form(&self) -> bool {
        let Self {
            view: _,
            epoch: _,
            cert1,
            timeout,
        } = self;
        cert1.has_digest_form() || timeout.has_digest_form()
    }
}

impl<T: NodeType> HasDigestForm for FetchedCertificate<T> {
    fn has_digest_form(&self) -> bool {
        match self {
            Self::Certificate2(certificate) => certificate.has_digest_form(),
            Self::Certificate1(certificate) => certificate.has_digest_form(),
            Self::EpochRootCertificate1(root) => {
                let EpochRootCertificate1 {
                    cert1,
                    // Its signatures are Schnorr signatures, which have no digest form.
                    state_cert: _,
                } = root.as_ref();
                cert1.has_digest_form()
            },
        }
    }
}
