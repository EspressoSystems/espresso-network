//! Messages by which a node learns that a peer holds a certificate, and
//! fetches it.
//!
//! A certificate whose signatures do not aggregate is too large to relay to
//! every peer. A node that obtains one says so instead, and a peer that could
//! not assemble it from the votes asks one such node for it.

use committable::Commitment;
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    simple_certificate::Certificate2,
    simple_vote::HasEpoch,
    traits::node_implementation::NodeType,
    vote::HasViewNumber,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Hash, Eq)]
#[serde(bound(deserialize = ""))]
pub enum CertificateFetchMessage<T: NodeType> {
    /// The sender holds the certificate. Broadcast.
    ///
    /// Unsigned: the transport authenticates the sender, and a hint is only a
    /// reason to ask it for the certificate.
    Hint(CertificateId<T>),
    /// Asks the recipient, which sent a hint, for the certificate.
    Request(CertificateId<T>),
    /// The certificate a request named.
    Response(FetchedCertificate<T>),
}

impl<T: NodeType> HasViewNumber for CertificateFetchMessage<T> {
    fn view_number(&self) -> ViewNumber {
        match self {
            Self::Hint(id) | Self::Request(id) => id.view,
            Self::Response(certificate) => certificate.id().view,
        }
    }
}

impl<T: NodeType> HasEpoch for CertificateFetchMessage<T> {
    fn epoch(&self) -> Option<EpochNumber> {
        match self {
            Self::Hint(id) | Self::Request(id) => Some(id.epoch),
            Self::Response(certificate) => Some(certificate.id().epoch),
        }
    }
}

/// A certificate, named by what it certifies.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Hash, Eq)]
#[serde(bound(deserialize = ""))]
pub struct CertificateId<T: NodeType> {
    pub kind: CertificateKind,
    pub view: ViewNumber,
    pub epoch: EpochNumber,
    pub leaf_commit: Commitment<Leaf2<T>>,
}

impl<T: NodeType> CertificateId<T> {
    pub fn of_certificate2(certificate: &Certificate2<T>) -> Self {
        Self {
            kind: CertificateKind::Certificate2,
            view: certificate.view_number(),
            epoch: certificate.data.epoch,
            leaf_commit: certificate.data.leaf_commit,
        }
    }
}

/// Which of a view's certificates a [`CertificateId`] names.
// Only append new variants: bincode tags variants by index.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Hash, Eq)]
pub enum CertificateKind {
    Certificate2,
}

/// A certificate sent in answer to a request.
// Only append new variants: bincode tags variants by index.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Hash, Eq)]
#[serde(bound(deserialize = ""))]
pub enum FetchedCertificate<T: NodeType> {
    Certificate2(Certificate2<T>),
}

impl<T: NodeType> FetchedCertificate<T> {
    /// The name a hint or a request has for this certificate.
    pub fn id(&self) -> CertificateId<T> {
        match self {
            Self::Certificate2(certificate) => CertificateId::of_certificate2(certificate),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;

    use committable::Commitment;
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::{
        data::{EpochNumber, ViewNumber},
        simple_certificate::Certificate2,
        simple_vote::Vote2Data,
    };

    use super::{CertificateFetchMessage, CertificateId, CertificateKind, FetchedCertificate};
    use crate::message::{MessageType, Unchecked, Validated};

    /// `MessageType::CertificateFetch`.
    const MESSAGE_TYPE_TAG: &str = "05000000";
    const HINT_TAG: &str = "00000000";
    const REQUEST_TAG: &str = "01000000";
    const RESPONSE_TAG: &str = "02000000";
    /// `CertificateKind::Certificate2` and `FetchedCertificate::Certificate2`.
    const CERTIFICATE2_TAG: &str = "00000000";
    const VIEW: &str = "0201000000000000";
    const EPOCH: &str = "0403000000000000";

    /// A commitment to 32 copies of `byte`, as it travels: the length of what
    /// follows, the `COMMIT` tag behind its own length, the length of the
    /// bytes, the bytes and a checksum.
    fn commitment(byte: &str, checksum: &str) -> String {
        [
            "3700000000000000",
            "0600000000000000",
            "434f4d4d4954",
            "2000000000000000",
            &byte.repeat(32),
            checksum,
        ]
        .concat()
    }

    fn leaf_commit() -> String {
        commitment("07", "9d")
    }

    fn id() -> CertificateId<TestTypes> {
        CertificateId {
            kind: CertificateKind::Certificate2,
            view: ViewNumber::new(0x0102),
            epoch: EpochNumber::new(0x0304),
            leaf_commit: Commitment::from_raw([7; 32]),
        }
    }

    /// The certificate `id()` names. It carries no signatures: their bytes are
    /// pinned with the certificate types.
    fn certificate() -> Certificate2<TestTypes> {
        let data = Vote2Data {
            leaf_commit: id().leaf_commit,
            epoch: id().epoch,
            block_number: 0x0506,
        };
        let vote_commitment = Commitment::from_raw([9; 32]);
        Certificate2::new(data, vote_commitment, id().view, None, PhantomData)
    }

    /// The bincode of `message` as it travels, in hex, having checked that
    /// it decodes to `message`.
    fn hex(message: CertificateFetchMessage<TestTypes>) -> String {
        let message = MessageType::<TestTypes, Validated>::CertificateFetch(message);
        let bytes = bincode::serialize(&message).unwrap();
        let decoded: MessageType<TestTypes, Unchecked> = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, message.into_unchecked());
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Pins the bytes of a hint and of a request, which differ in their tag
    /// alone. A node that changed them could not fetch from its peers.
    #[test]
    fn test_certificate_hint_and_request_reference_bytes() {
        let id_bytes = [CERTIFICATE2_TAG, VIEW, EPOCH, &leaf_commit()].concat();

        assert_eq!(
            hex(CertificateFetchMessage::Hint(id())),
            [MESSAGE_TYPE_TAG, HINT_TAG, &id_bytes].concat()
        );
        assert_eq!(
            hex(CertificateFetchMessage::Request(id())),
            [MESSAGE_TYPE_TAG, REQUEST_TAG, &id_bytes].concat()
        );
    }

    /// Pins the bytes of a response, and that the certificate in it has the
    /// name a request for it carries.
    #[test]
    fn test_certificate_response_reference_bytes() {
        const BLOCK_NUMBER: &str = "0605000000000000";
        const NO_SIGNATURES: &str = "00";

        let response = FetchedCertificate::Certificate2(certificate());
        assert_eq!(response.id(), id());

        assert_eq!(
            hex(CertificateFetchMessage::Response(response)),
            [
                MESSAGE_TYPE_TAG,
                RESPONSE_TAG,
                CERTIFICATE2_TAG,
                // The certificate: its data, vote commitment, view and signatures.
                &leaf_commit(),
                EPOCH,
                BLOCK_NUMBER,
                &commitment("09", "a2"),
                VIEW,
                NO_SIGNATURES,
            ]
            .concat()
        );
    }
}
