//! Finding certificates in digest form in the types that carry certificates.

use super::{Leaf2, ViewChangeEvidence2};
use crate::{
    new_protocol::Proposal,
    simple_certificate::{
        LatestTimeoutSignatures, SimpleCertificate, Threshold, TimeoutCertificate3,
        TimeoutEvidence, TimeoutSignatures,
    },
    simple_vote::Voteable,
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
};

/// A value that may carry certificates, at any depth.
///
/// A certificate in digest form passes no signature check, but a node does not check every
/// certificate it receives. So it asks this of a consensus message from a peer.
///
/// An implementation for a type that carries certificates names every field of the type: a new
/// field does not compile until its certificates are looked at.
pub trait HasDigestForm {
    /// Whether any certificate in the value is in digest form, without its signatures.
    fn has_digest_form(&self) -> bool;
}

impl<T: NodeType> Leaf2<T> {
    /// Whether any certificate but the `justify_qc` is in digest form.
    pub fn has_digest_form_beside_justify_qc(&self) -> bool {
        let Self {
            view_number: _,
            justify_qc: _,
            next_epoch_justify_qc,
            parent_commitment: _,
            block_header: _,
            upgrade_certificate,
            block_payload: _,
            view_change_evidence,
            next_drb_result: _,
            with_epoch: _,
        } = self;
        next_epoch_justify_qc.has_digest_form()
            || upgrade_certificate.has_digest_form()
            || view_change_evidence.has_digest_form()
    }
}

impl<T: NodeType> HasDigestForm for Leaf2<T> {
    fn has_digest_form(&self) -> bool {
        self.justify_qc.has_digest_form() || self.has_digest_form_beside_justify_qc()
    }
}

impl<T: NodeType> HasDigestForm for Proposal<T> {
    fn has_digest_form(&self) -> bool {
        let Self {
            block_header: _,
            view_number: _,
            epoch: _,
            justify_qc,
            next_epoch_justify_qc,
            upgrade_certificate,
            view_change_evidence,
            next_drb_result: _,
            // Its signatures are Schnorr signatures, which have no digest form.
            state_cert: _,
        } = self;
        justify_qc.has_digest_form()
            || next_epoch_justify_qc.has_digest_form()
            || upgrade_certificate.has_digest_form()
            || view_change_evidence.has_digest_form()
    }
}

impl<T: NodeType> HasDigestForm for ViewChangeEvidence2<T> {
    fn has_digest_form(&self) -> bool {
        match self {
            Self::Timeout(cert) => cert.has_digest_form(),
            Self::ViewSync(cert) => cert.has_digest_form(),
            Self::Timeout3(cert) => cert.has_digest_form(),
        }
    }
}

impl<T: NodeType> HasDigestForm for TimeoutEvidence<T> {
    fn has_digest_form(&self) -> bool {
        match self {
            Self::V2(cert) => cert.has_digest_form(),
            Self::V3(cert) => cert.has_digest_form(),
        }
    }
}

impl<T: NodeType> HasDigestForm for TimeoutCertificate3<T> {
    fn has_digest_form(&self) -> bool {
        let Self {
            view_number: _,
            epoch: _,
            latest:
                LatestTimeoutSignatures {
                    lock_cert,
                    signatures,
                },
            earlier,
        } = self;
        lock_cert.has_digest_form()
            || T::SignatureKey::is_digest_form(signatures)
            || earlier.iter().any(
                |TimeoutSignatures {
                     lock: _,
                     signatures,
                 }| { T::SignatureKey::is_digest_form(signatures) },
            )
    }
}

impl<T: NodeType, V: Voteable<T>, S: Threshold<T>> HasDigestForm for SimpleCertificate<T, V, S> {
    fn has_digest_form(&self) -> bool {
        self.signatures
            .as_ref()
            .is_some_and(T::SignatureKey::is_digest_form)
    }
}

impl<C: HasDigestForm> HasDigestForm for Option<C> {
    fn has_digest_form(&self) -> bool {
        self.as_ref().is_some_and(C::has_digest_form)
    }
}
