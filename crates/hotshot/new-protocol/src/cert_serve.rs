use std::collections::{BTreeMap, HashSet};

use hotshot_types::{
    data::ViewNumber,
    simple_certificate::{Certificate1, Certificate2, LightClientStateUpdateCertificateV2},
    traits::node_implementation::NodeType,
};

use crate::{
    consensus::Consensus,
    helpers::{ViewEpoch, certifies_epoch_root},
    message::certificate::{
        CertificateId, CertificateKind, EpochRootCertificate1, FetchedCertificate,
    },
};

/// The serving half of certificate fetching.
///
/// A node that announced a certificate it does not relay hands it to the
/// peers that ask. It keeps no copy of its own: it answers from the
/// certificates consensus retains, for as long as consensus retains them.
pub struct CertificateServer<T: NodeType> {
    /// The peers each certificate was sent to. A peer needs a certificate
    /// once, and asking again must not buy it another copy.
    served: BTreeMap<ViewEpoch, HashSet<(CertificateKind, T::SignatureKey)>>,
}

impl<T: NodeType> Default for CertificateServer<T> {
    fn default() -> Self {
        Self {
            served: BTreeMap::new(),
        }
    }
}

impl<T: NodeType> CertificateServer<T> {
    /// The certificate to send `requester` in answer to its request for `id`.
    ///
    /// None if this node does not hold the certificate, or has sent it to
    /// `requester` before. Nothing is recorded for a certificate this node
    /// does not hold, so what is kept is bounded by what consensus retains.
    ///
    /// The `Certificate1` of an epoch root is sent with its state certificate,
    /// and not at all while this node lacks that: a requester drops it alone,
    /// and the peer can still be served once the state certificate arrives.
    pub fn response(
        &mut self,
        id: &CertificateId<T>,
        requester: &T::SignatureKey,
        consensus: &Consensus<T>,
    ) -> Option<FetchedCertificate<T>> {
        let held = Held::of(id, consensus)?;
        self.served
            .entry(ViewEpoch(id.view, id.epoch))
            .or_default()
            .insert((id.kind, requester.clone()))
            .then(|| held.cloned())
    }

    /// Forget who was sent the certificates of views before `floor`, the
    /// decide floor, which consensus has dropped.
    pub fn gc(&mut self, floor: ViewNumber) {
        self.served = self.served.split_off(&ViewEpoch::start(floor));
    }
}

/// A certificate consensus holds, borrowed: a certificate can be large, and
/// is copied only to be sent.
enum Held<'a, T: NodeType> {
    Certificate1(&'a Certificate1<T>),
    Certificate2(&'a Certificate2<T>),
    EpochRootCertificate1(
        &'a Certificate1<T>,
        &'a LightClientStateUpdateCertificateV2<T>,
    ),
}

impl<'a, T: NodeType> Held<'a, T> {
    /// The certificate `id` names, if consensus holds it.
    fn of(id: &CertificateId<T>, consensus: &'a Consensus<T>) -> Option<Self> {
        match id.kind {
            CertificateKind::Certificate1 => {
                let cert1 = consensus
                    .cert1_in(id.view, id.epoch)
                    .filter(|cert1| cert1.data.leaf_commit == id.leaf_commit)?;
                if !certifies_epoch_root(cert1, consensus.epoch_length) {
                    return Some(Self::Certificate1(cert1));
                }
                let state_cert = consensus.state_cert_of(cert1)?;
                Some(Self::EpochRootCertificate1(cert1, state_cert))
            },
            CertificateKind::Certificate2 => consensus
                .cert2_in(id.view, id.epoch)
                .filter(|cert2| cert2.data.leaf_commit == id.leaf_commit)
                .map(Self::Certificate2),
        }
    }

    fn cloned(self) -> FetchedCertificate<T> {
        match self {
            Self::Certificate1(cert1) => FetchedCertificate::Certificate1(cert1.clone()),
            Self::Certificate2(cert2) => FetchedCertificate::Certificate2(cert2.clone()),
            Self::EpochRootCertificate1(cert1, state_cert) => {
                FetchedCertificate::EpochRootCertificate1(Box::new(EpochRootCertificate1 {
                    cert1: cert1.clone(),
                    state_cert: state_cert.clone(),
                }))
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use committable::Commitment;
    use hotshot_example_types::node_types::TestTypes;
    use hotshot_types::{
        data::ViewNumber, signature_key::BLSPubKey, traits::signature_key::SignatureKey,
    };

    use super::CertificateServer;
    use crate::{
        cert_verifier::ValidCert,
        consensus::ConsensusInput,
        message::certificate::{CertificateId, EpochRootCertificate1, FetchedCertificate},
        tests::common::utils::{ConsensusHarness, TestData, TestView, build_state_cert_for_test},
    };

    fn key(index: u64) -> BLSPubKey {
        BLSPubKey::generated_from_seed_indexed([0; 32], index).0
    }

    /// A node that holds both certificates of view 1, and the name of its
    /// `Certificate2`.
    async fn holder() -> (ConsensusHarness, CertificateId<TestTypes>) {
        let (harness, view) = holder_of_view().await;
        (harness, CertificateId::of_certificate2(&view.cert2))
    }

    async fn holder_of_view() -> (ConsensusHarness, TestView) {
        let view = TestData::new(1).await.views.swap_remove(0);
        let mut harness = ConsensusHarness::new(0).await;
        harness.apply(view.cert1_input()).await;
        harness.apply(view.cert2_input()).await;
        (harness, view)
    }

    /// The certificate a request names is what the node answers with.
    #[tokio::test]
    async fn a_held_certificate_is_served() {
        let (harness, id) = holder().await;
        let mut server = CertificateServer::default();

        let Some(FetchedCertificate::Certificate2(cert2)) =
            server.response(&id, &key(1), &harness.consensus)
        else {
            panic!("the node answers with its Certificate2");
        };
        assert_eq!(CertificateId::of_certificate2(&cert2), id);
    }

    /// A request for the `Certificate1` of a view is answered with it, and
    /// does not use up the peer's answer for the `Certificate2` of the view.
    #[tokio::test]
    async fn each_kind_of_certificate_is_served() {
        let (harness, view) = holder_of_view().await;
        let cert1 = CertificateId::of_certificate1(&view.cert1);
        let cert2 = CertificateId::of_certificate2(&view.cert2);
        let mut server = CertificateServer::default();

        assert_eq!(
            server.response(&cert1, &key(1), &harness.consensus),
            Some(FetchedCertificate::Certificate1(view.cert1.clone()))
        );
        assert_eq!(
            server.response(&cert2, &key(1), &harness.consensus),
            Some(FetchedCertificate::Certificate2(view.cert2.clone()))
        );
        assert!(
            server
                .response(&cert1, &key(1), &harness.consensus)
                .is_none()
        );
        assert!(
            server
                .response(&cert2, &key(1), &harness.consensus)
                .is_none()
        );
    }

    /// The `Certificate1` of an epoch root is sent with its state certificate.
    #[tokio::test]
    async fn an_epoch_root_certificate1_is_served_with_its_state_certificate() {
        let root = TestData::epoch_root().await;
        let mut harness = ConsensusHarness::new(0).await;
        harness.apply(root.cert1_input()).await;
        let id = CertificateId::of_certificate1(&root.cert1);

        assert_eq!(
            CertificateServer::default().response(&id, &key(1), &harness.consensus),
            Some(FetchedCertificate::EpochRootCertificate1(Box::new(
                EpochRootCertificate1 {
                    cert1: root.cert1,
                    state_cert: root.state_cert.unwrap(),
                }
            )))
        );
    }

    /// A node that holds the `Certificate1` of an epoch root without its state
    /// certificate, or with one of another view, answers nothing and records
    /// nothing, so the peer is served once the state certificate arrives.
    #[tokio::test]
    async fn an_epoch_root_certificate1_is_not_served_without_its_state_certificate() {
        let root = TestData::epoch_root().await;
        let mut harness = ConsensusHarness::new(0).await;
        let cert1 = ValidCert::new(root.cert1.clone(), root.epoch_number);
        harness.apply(ConsensusInput::Certificate1(cert1)).await;
        let id = CertificateId::of_certificate1(&root.cert1);
        let mut server = CertificateServer::default();

        assert!(server.response(&id, &key(1), &harness.consensus).is_none());
        let state_cert = root.state_cert.clone().unwrap();
        let of_another_view = build_state_cert_for_test(
            &root.proposal.data.block_header,
            root.view_number + 1,
            root.epoch_number,
            &state_cert.next_stake_table_state,
            state_cert.signatures.len() as u64,
        );
        harness.consensus.seed_state_cert(of_another_view);
        assert!(server.response(&id, &key(1), &harness.consensus).is_none());
        assert!(server.served.is_empty());

        harness.apply(root.cert1_input()).await;
        assert!(
            server.response(&id, &key(1), &harness.consensus).is_some(),
            "the refused requests did not use up the peer's answer"
        );
    }

    /// Each peer is sent a certificate once: asking again buys nothing, and
    /// one peer asking does not use up another's answer.
    #[tokio::test]
    async fn a_peer_is_served_a_certificate_once() {
        let (harness, id) = holder().await;
        let mut server = CertificateServer::default();

        assert!(server.response(&id, &key(1), &harness.consensus).is_some());
        assert!(server.response(&id, &key(1), &harness.consensus).is_none());
        assert!(server.response(&id, &key(2), &harness.consensus).is_some());
    }

    /// A request for a certificate the node does not hold gets no answer and
    /// leaves nothing behind, whether it names another view or another leaf.
    #[tokio::test]
    async fn a_certificate_the_node_does_not_hold_is_not_served() {
        let (harness, id) = holder().await;
        let mut server = CertificateServer::default();
        let other_view = CertificateId {
            view: id.view + 1,
            ..id
        };
        let other_leaf = CertificateId {
            leaf_commit: Commitment::from_raw([7; 32]),
            ..id
        };

        for id in [other_view, other_leaf] {
            assert!(server.response(&id, &key(1), &harness.consensus).is_none());
        }
        assert!(server.served.is_empty());
        assert!(
            server.response(&id, &key(1), &harness.consensus).is_some(),
            "the refused requests did not use up the peer's answer"
        );
    }

    /// Garbage collection keeps the record of the views consensus still
    /// holds certificates of, which start at the floor.
    #[tokio::test]
    async fn gc_keeps_the_record_from_the_floor_on() {
        let (harness, id) = holder().await;
        let mut server = CertificateServer::default();
        server.response(&id, &key(1), &harness.consensus);

        server.gc(id.view);
        assert!(server.response(&id, &key(1), &harness.consensus).is_none());

        server.gc(ViewNumber::new(id.view.u64() + 1));
        assert!(server.served.is_empty());
    }
}
