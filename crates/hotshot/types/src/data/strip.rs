//! Taking the signatures out of the SLH-DSA certificates of a value, and putting them back.
//!
//! The signatures are nearly all of an SLH-DSA certificate, and a commitment covers only their
//! digest. So a node can store a leaf with its certificates in digest form, and keep the
//! signatures apart for as long as something needs them.

use super::{Leaf2, ViewChangeEvidence2};
use crate::{
    simple_certificate::{
        LatestTimeoutSignatures, SimpleCertificate, Threshold, TimeoutCertificate3,
        TimeoutSignatures,
    },
    simple_vote::Voteable,
    slh_dsa::{CertificateError, StrippedSignatures},
    traits::{node_implementation::NodeType, signature_key::SignatureKey},
};

/// A value whose certificates can be stored without their signatures.
///
/// Neither direction changes the value's commitment. Equality does compare signatures, so a value
/// is not equal to its stripped form: compare the commitments instead.
pub trait StripSignatures: Sized {
    type Key: SignatureKey;

    /// The signatures and signer bits of every certificate in the value, at any depth.
    fn certificates_mut(&mut self) -> Vec<&mut <Self::Key as SignatureKey>::QcType>;

    /// Replaces every SLH-DSA certificate by its digest form, and returns the signatures it
    /// removed. BLS and dual certificates stay as they are: they have no digest form.
    fn strip_signatures(mut self) -> (Self, StrippedSignatures) {
        let removed = self
            .certificates_mut()
            .into_iter()
            .filter_map(Self::Key::strip_signatures)
            .collect();
        (self, removed)
    }

    /// Puts `signatures` back into the certificates whose digest they are under.
    ///
    /// A certificate whose digest is not in `signatures` stays in digest form: its signatures may
    /// be gone for good.
    ///
    /// # Errors
    /// If the signatures under a certificate's digest are not the ones the certificate had.
    fn restore_signatures(
        mut self,
        signatures: &StrippedSignatures,
    ) -> Result<Self, CertificateError> {
        for certificate in self.certificates_mut() {
            Self::Key::restore_signatures(certificate, signatures)?;
        }
        Ok(self)
    }
}

impl<T: NodeType> StripSignatures for Leaf2<T> {
    type Key = T::SignatureKey;

    fn certificates_mut(&mut self) -> Vec<&mut <Self::Key as SignatureKey>::QcType> {
        // Names every field, so a new one does not compile until its certificates are included.
        let Self {
            view_number: _,
            justify_qc,
            next_epoch_justify_qc,
            parent_commitment: _,
            block_header: _,
            upgrade_certificate,
            block_payload: _,
            view_change_evidence,
            next_drb_result: _,
            with_epoch: _,
        } = self;
        let mut certificates = justify_qc.certificates_mut();
        if let Some(next_epoch_justify_qc) = next_epoch_justify_qc {
            certificates.extend(next_epoch_justify_qc.certificates_mut());
        }
        if let Some(upgrade_certificate) = upgrade_certificate {
            certificates.extend(upgrade_certificate.certificates_mut());
        }
        if let Some(evidence) = view_change_evidence {
            certificates.extend(evidence.certificates_mut());
        }
        certificates
    }
}

impl<T: NodeType> StripSignatures for ViewChangeEvidence2<T> {
    type Key = T::SignatureKey;

    fn certificates_mut(&mut self) -> Vec<&mut <Self::Key as SignatureKey>::QcType> {
        match self {
            Self::Timeout(certificate) => certificate.certificates_mut(),
            Self::ViewSync(certificate) => certificate.certificates_mut(),
            Self::Timeout3(certificate) => certificate.certificates_mut(),
        }
    }
}

impl<T: NodeType> StripSignatures for TimeoutCertificate3<T> {
    type Key = T::SignatureKey;

    fn certificates_mut(&mut self) -> Vec<&mut <Self::Key as SignatureKey>::QcType> {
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
        let mut certificates = vec![signatures];
        if let Some(lock_cert) = lock_cert {
            certificates.extend(lock_cert.certificates_mut());
        }
        certificates.extend(earlier.iter_mut().map(
            |TimeoutSignatures {
                 lock: _,
                 signatures,
             }| signatures,
        ));
        certificates
    }
}

impl<T: NodeType, V: Voteable<T>, S: Threshold<T>> StripSignatures for SimpleCertificate<T, V, S> {
    type Key = T::SignatureKey;

    fn certificates_mut(&mut self) -> Vec<&mut <Self::Key as SignatureKey>::QcType> {
        self.signatures.iter_mut().collect()
    }
}
