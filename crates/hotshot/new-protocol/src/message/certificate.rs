//! Messages by which a node learns that a peer holds a certificate, and
//! fetches it.
//!
//! A certificate whose signatures do not aggregate is too large to relay to
//! every peer. A node that obtains one says so instead, and a peer that could
//! not assemble it from the votes asks one such node for it.

use committable::Commitment;
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
    simple_vote::{HasEpoch, LockView},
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
    /// A `Certificate1` that names no epoch is named under the genesis epoch,
    /// which is where consensus keeps it.
    pub fn of_certificate1(certificate: &Certificate1<T>) -> Self {
        let lock = LockView::of(certificate);
        Self {
            kind: CertificateKind::Certificate1,
            view: lock.view,
            epoch: lock.epoch,
            leaf_commit: certificate.data.leaf_commit,
        }
    }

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
    Certificate1,
}

/// A certificate sent in answer to a request.
// Only append new variants: bincode tags variants by index.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Hash, Eq)]
#[serde(bound(deserialize = ""))]
pub enum FetchedCertificate<T: NodeType> {
    Certificate2(Certificate2<T>),
    Certificate1(Certificate1<T>),
    /// The answer to a request for the `Certificate1` of an epoch's root
    /// block. Boxed for the size of the state certificate; the box does not
    /// show in the encoding.
    EpochRootCertificate1(Box<EpochRootCertificate1<T>>),
}

impl<T: NodeType> FetchedCertificate<T> {
    /// The name a hint or a request has for this certificate.
    pub fn id(&self) -> CertificateId<T> {
        match self {
            Self::Certificate2(certificate) => CertificateId::of_certificate2(certificate),
            Self::Certificate1(certificate) => CertificateId::of_certificate1(certificate),
            Self::EpochRootCertificate1(root) => CertificateId::of_certificate1(&root.cert1),
        }
    }
}

/// The `Certificate1` of an epoch's root block, with the light client state
/// certificate formed from the same votes.
///
/// The block after the root carries the state certificate, so a node that
/// holds the `Certificate1` alone can lock on the root block but cannot
/// propose on it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Hash, Eq)]
#[serde(bound(deserialize = ""))]
pub struct EpochRootCertificate1<T: NodeType> {
    pub cert1: Certificate1<T>,
    pub state_cert: LightClientStateUpdateCertificateV2<T>,
}

impl<T: NodeType> HasViewNumber for EpochRootCertificate1<T> {
    fn view_number(&self) -> ViewNumber {
        self.cert1.view_number()
    }
}

impl<T: NodeType> HasEpoch for EpochRootCertificate1<T> {
    fn epoch(&self) -> Option<EpochNumber> {
        self.cert1.epoch()
    }
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;

    use committable::Commitment;
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::{
        data::{EpochNumber, ViewNumber},
        simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
        simple_vote::{QuorumData2, Vote2Data},
    };

    use super::{
        CertificateFetchMessage, CertificateId, CertificateKind, EpochRootCertificate1,
        FetchedCertificate,
    };
    use crate::message::{MessageType, Unchecked, Validated};

    /// `MessageType::CertificateFetch`.
    const MESSAGE_TYPE_TAG: &str = "05000000";
    const HINT_TAG: &str = "00000000";
    const REQUEST_TAG: &str = "01000000";
    const RESPONSE_TAG: &str = "02000000";
    /// `CertificateKind::Certificate2` and `FetchedCertificate::Certificate2`.
    const CERTIFICATE2_TAG: &str = "00000000";
    /// `CertificateKind::Certificate1` and `FetchedCertificate::Certificate1`.
    const CERTIFICATE1_TAG: &str = "01000000";
    const VIEW: &str = "0201000000000000";
    const EPOCH: &str = "0403000000000000";
    const BLOCK_NUMBER: &str = "0605000000000000";
    const NO_SIGNATURES: &str = "00";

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

    fn id(kind: CertificateKind) -> CertificateId<TestTypes> {
        CertificateId {
            kind,
            view: ViewNumber::new(0x0102),
            epoch: EpochNumber::new(0x0304),
            leaf_commit: Commitment::from_raw([7; 32]),
        }
    }

    /// The `Certificate1` that `id` names. It carries no signatures: their
    /// bytes are pinned with the certificate types.
    fn certificate1() -> Certificate1<TestTypes> {
        let id = id(CertificateKind::Certificate1);
        let data = QuorumData2 {
            leaf_commit: id.leaf_commit,
            epoch: Some(id.epoch),
            block_number: Some(0x0506),
        };
        let vote_commitment = Commitment::from_raw([9; 32]);
        Certificate1::new(data, vote_commitment, id.view, None, PhantomData)
    }

    /// The `Certificate2` that `id` names, without signatures either.
    fn certificate2() -> Certificate2<TestTypes> {
        let id = id(CertificateKind::Certificate2);
        let data = Vote2Data {
            leaf_commit: id.leaf_commit,
            epoch: id.epoch,
            block_number: 0x0506,
        };
        let vote_commitment = Commitment::from_raw([9; 32]);
        Certificate2::new(data, vote_commitment, id.view, None, PhantomData)
    }

    /// The bincode of `message` as it travels, in hex, having checked that
    /// it decodes to `message`.
    fn hex(message: CertificateFetchMessage<TestTypes>) -> String {
        let message = MessageType::<TestTypes, Validated>::CertificateFetch(message);
        let bytes = bincode::serialize(&message).unwrap();
        let decoded: MessageType<TestTypes, Unchecked> = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, message.into_unchecked());
        to_hex(&bytes)
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Pins the bytes of a hint and of a request, which differ in their tag
    /// alone, for each kind of certificate. A node that changed them could
    /// not fetch from its peers.
    #[test]
    fn test_certificate_hint_and_request_reference_bytes() {
        for (kind, kind_tag) in [
            (CertificateKind::Certificate2, CERTIFICATE2_TAG),
            (CertificateKind::Certificate1, CERTIFICATE1_TAG),
        ] {
            let id_bytes = [kind_tag, VIEW, EPOCH, &leaf_commit()].concat();

            assert_eq!(
                hex(CertificateFetchMessage::Hint(id(kind))),
                [MESSAGE_TYPE_TAG, HINT_TAG, &id_bytes].concat()
            );
            assert_eq!(
                hex(CertificateFetchMessage::Request(id(kind))),
                [MESSAGE_TYPE_TAG, REQUEST_TAG, &id_bytes].concat()
            );
        }
    }

    /// Pins the bytes of a response, and that the certificate in it has the
    /// name a request for it carries.
    #[test]
    fn test_certificate_response_reference_bytes() {
        let response = FetchedCertificate::Certificate2(certificate2());
        assert_eq!(response.id(), id(CertificateKind::Certificate2));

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

    /// Pins the bytes of a response that carries a `Certificate1`, whose
    /// epoch and block number are optional and present.
    #[test]
    fn test_certificate1_response_reference_bytes() {
        let response = FetchedCertificate::Certificate1(certificate1());
        assert_eq!(response.id(), id(CertificateKind::Certificate1));

        assert_eq!(
            hex(CertificateFetchMessage::Response(response)),
            [
                MESSAGE_TYPE_TAG,
                RESPONSE_TAG,
                CERTIFICATE1_TAG,
                &certificate1_bytes()
            ]
            .concat()
        );
    }

    /// Pins the bytes of a response that carries the `Certificate1` of an
    /// epoch root with its state certificate: the `Certificate1` as a response
    /// carries it alone, then the state certificate as a proposal carries it,
    /// which the message vectors pin.
    #[test]
    fn test_epoch_root_certificate1_response_reference_bytes() {
        const EPOCH_ROOT_CERTIFICATE1_TAG: &str = "02000000";

        let state_cert = LightClientStateUpdateCertificateV2::<TestTypes>::genesis();
        let response = FetchedCertificate::EpochRootCertificate1(Box::new(EpochRootCertificate1 {
            cert1: certificate1(),
            state_cert: state_cert.clone(),
        }));
        assert_eq!(response.id(), id(CertificateKind::Certificate1));

        assert_eq!(
            hex(CertificateFetchMessage::Response(response)),
            [
                MESSAGE_TYPE_TAG,
                RESPONSE_TAG,
                EPOCH_ROOT_CERTIFICATE1_TAG,
                &certificate1_bytes(),
                &to_hex(&bincode::serialize(&state_cert).unwrap()),
            ]
            .concat()
        );
    }

    /// The bytes of [`certificate1`]: its data, vote commitment, view and
    /// signatures.
    fn certificate1_bytes() -> String {
        const PRESENT: &str = "01";
        [
            &leaf_commit(),
            PRESENT,
            EPOCH,
            PRESENT,
            BLOCK_NUMBER,
            &commitment("09", "a2"),
            VIEW,
            NO_SIGNATURES,
        ]
        .concat()
    }

    /// A `Certificate1` that names no epoch has the name consensus keeps it
    /// under, at the genesis epoch.
    #[test]
    fn test_certificate1_without_an_epoch_is_named_at_genesis() {
        let mut certificate = certificate1();
        certificate.data.epoch = None;

        let named = CertificateId::of_certificate1(&certificate);

        assert_eq!(named.epoch, EpochNumber::genesis());
    }
}
