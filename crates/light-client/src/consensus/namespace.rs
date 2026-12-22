use anyhow::{Context, Result, bail, ensure};
use espresso_types::{Header, NamespaceId, NsProof, Transaction};
use hotshot_types::data::VidCommon;
use serde::{Deserialize, Serialize};

use super::payload::check_vid_param;

/// Information required to verify a payload.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]

pub struct NamespaceProof {
    proof: Option<NonEmptyNamespaceProof>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct NonEmptyNamespaceProof {
    proof: NsProof,
    common: VidCommon,
}

impl NamespaceProof {
    /// Construct a [`NamespaceProof`].
    ///
    /// Takes the underlying [`NsProof`], plus corresponding [`VidCommon`] data to allow a client to
    /// verify the proof.
    pub fn new(proof: NsProof, common: VidCommon) -> Self {
        Self {
            proof: Some(NonEmptyNamespaceProof { proof, common }),
        }
    }

    /// Create a trivial proof for a namespace which is not present in a given block.
    pub fn not_present() -> Self {
        Self { proof: None }
    }

    /// Inspect the namespace proof and the VID common data it is checked against, without
    /// verifying them.
    ///
    /// [`None`] for a trivial proof, which claims the namespace is not present in the block.
    pub fn contents(&self) -> Option<(&NsProof, &VidCommon)> {
        self.proof
            .as_ref()
            .map(|proof| (&proof.proof, &proof.common))
    }

    /// Verify a [`NamespaceProof`].
    ///
    /// `total_weight` is the VID total weight of the stake table the block was dispersed with,
    /// which the light client derives itself rather than taking from the proof. A trivial proof
    /// needs none, and any other proof is rejected without one. If the data in this proof matches
    /// the expected `header` and belongs to `namespace`, the list of transactions from the
    /// namespace is returned.
    pub fn verify(
        &self,
        header: &Header,
        namespace: NamespaceId,
        total_weight: Option<usize>,
    ) -> Result<Vec<Transaction>> {
        let Some(proof) = &self.proof else {
            // A trivial proof is a claim that the requested namespace is not present in the
            // namespace table. We need to verify this claim.
            if let Some(ix) = header.ns_table().find_ns_id(&namespace) {
                bail!(
                    "received trivial proof for missing namespace, but requested namespace \
                     {namespace} is present at position {ix:?}"
                );
            }
            return Ok(vec![]);
        };

        let total_weight =
            total_weight.context("no VID total weight to check the proof's common against")?;
        check_vid_param(&proof.common, total_weight)?;
        let (txs, ns) = proof
            .proof
            .verify(
                header.ns_table(),
                &header.payload_commitment(),
                &proof.common,
            )
            .context("invalid namespace proof")?;
        ensure!(
            ns == namespace,
            "proof is for wrong namespace {ns}, expected namespace {namespace}"
        );
        Ok(txs)
    }
}

#[cfg(test)]
mod test {
    use espresso_types::{
        Leaf2, NodeState, NsIndex,
        v0_3::{AvidMIncorrectEncodingNsProof, AvidMNsProof},
    };
    use hotshot_query_service_types::availability::TransactionIndex;
    use hotshot_types::{
        data::{VidCommitment, ns_table::parse_ns_table},
        traits::block_contents::EncodeBytes,
        vid::avidm::{AvidMParam, AvidMScheme, init_avidm_param},
    };
    use versions::FEE_VERSION;

    use super::*;
    use crate::testing::TestClient;

    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_non_empty() {
        let client = TestClient::default();
        let leaf = client.leaf(1).await;
        let payload = client.payload(1).await;
        let common = client.vid_common(1).await;

        let tx = payload
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap();
        let total_weight = client.vid_total_weight(1).await;
        let proof =
            NamespaceProof::new(NsProof::new(&payload, &0.into(), &common).unwrap(), common);
        assert_eq!(
            proof
                .verify(leaf.header(), tx.namespace(), Some(total_weight))
                .unwrap(),
            vec![tx.clone()]
        );

        // Check that a trivial proof is not accepted for a non-trivial namespace.
        let err = NamespaceProof::not_present()
            .verify(leaf.header(), tx.namespace(), Some(total_weight))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("received trivial proof for missing namespace"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_empty() {
        let leaf = Leaf2::genesis(&Default::default(), &NodeState::mock(), FEE_VERSION).await;
        let proof = NamespaceProof::not_present();

        assert_eq!(
            proof
                .verify(leaf.block_header(), 0u64.into(), None)
                .unwrap(),
            vec![]
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_invalid_wrong_payload() {
        let client = TestClient::default();

        let payload1 = client.payload(1).await;
        let common1 = client.vid_common(1).await;
        let tx = payload1
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap();
        let proof = NamespaceProof::new(
            NsProof::new(&payload1, &0.into(), &common1).unwrap(),
            common1,
        );

        let leaf2 = client.leaf(2).await;
        let total_weight = client.vid_total_weight(2).await;
        let err = proof
            .verify(leaf2.header(), tx.namespace(), Some(total_weight))
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid namespace proof"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_invalid_wrong_namespace() {
        let client = TestClient::default();
        let leaf = client.leaf(1).await;
        let payload = client.payload(1).await;
        let common = client.vid_common(1).await;

        let tx = payload
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap();
        let proof =
            NamespaceProof::new(NsProof::new(&payload, &0.into(), &common).unwrap(), common);
        let err = proof
            .verify(
                leaf.header(),
                NamespaceId::from(u64::from(tx.namespace()) + 1),
                Some(client.vid_total_weight(1).await),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("proof is for wrong namespace"),
            "{err:#}"
        );
    }

    /// The commitment does not bind the VID parameters a provider sends along with a proof, so
    /// they are checked against the stake table before they drive any computation.
    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_rejects_forged_vid_param() {
        let client = TestClient::default();
        let leaf = client.leaf(1).await;
        let payload = client.payload(1).await;
        let common = client.vid_common(1).await;

        let tx = payload
            .transaction(&TransactionIndex {
                ns_index: 0.into(),
                position: 0,
            })
            .unwrap();
        let ns_proof = NsProof::new(&payload, &0.into(), &common).unwrap();
        let VidCommon::V1(param) = common else {
            panic!("the test client serves AvidM commons");
        };
        let forged = VidCommon::V1(AvidMParam {
            recovery_threshold: 0,
            ..param
        });

        let err = NamespaceProof::new(ns_proof, forged)
            .verify(
                leaf.header(),
                tx.namespace(),
                Some(client.vid_total_weight(1).await),
            )
            .unwrap_err();
        assert!(err.to_string().contains("stake table"), "{err:#}");
    }

    /// Nothing binds the V1 VID parameter to the commitment, so a server can pick one with
    /// `total_weights = 1` and turn any honest share into a bad-encoding proof for a namespace
    /// that fits one erasure-coding chunk.
    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_rejects_bad_encoding_proof_under_forged_param() {
        let client = TestClient::default();
        let height = 1;
        let namespace = NamespaceId::from(1u32);
        client
            .add_block(height, vec![Transaction::new(namespace, vec![7; 20])])
            .await;
        let header = client.leaf(height).await.header().clone();
        let bytes = client.payload(height).await.encode();
        let VidCommon::V1(param) = client.vid_common(height as u64).await else {
            panic!("test harness builds V1 blocks");
        };
        assert!(param.recovery_threshold > 1);

        let weights = vec![1; param.total_weights];
        let ns_table = parse_ns_table(bytes.len(), &header.ns_table().encode());
        let (commit, shares) =
            AvidMScheme::ns_disperse(&param, &weights, &bytes, ns_table).unwrap();
        assert_eq!(VidCommitment::V1(commit), header.payload_commitment());

        let forged = init_avidm_param(1).unwrap();
        let proof = AvidMIncorrectEncodingNsProof::new(
            &shares,
            header.ns_table(),
            &NsIndex::from(0),
            &header.payload_commitment(),
            &forged,
        )
        .unwrap();
        let proof = NamespaceProof::new(NsProof::V1IncorrectEncoding(proof), VidCommon::V1(forged));

        proof
            .verify(&header, namespace, Some(param.total_weights))
            .unwrap_err();
        // the weight is the only thing standing in the way
        assert_eq!(proof.verify(&header, namespace, Some(1)).unwrap(), vec![]);
    }

    /// Over the same evaluation points, a polynomial of degree below the recovery threshold `k`
    /// also has degree below any `k' > k`. So under a param with a larger threshold, a namespace
    /// payload with zeros spliced in after every `k`-element chunk has the same codewords and
    /// the same commitment as the real one.
    #[tokio::test]
    #[test_log::test]
    async fn test_namespace_proof_rejects_spliced_payload_under_forged_param() {
        // Payload bytes AvidM packs into each BN254 field element.
        const ELEM_BYTES: usize = 31;

        let client = TestClient::default();
        let height = 1;
        let namespace = NamespaceId::from(1u32);
        let tx = Transaction::new(namespace, vec![7; 20_000]);
        client.add_block(height, vec![tx.clone()]).await;
        let header = client.leaf(height).await.header().clone();
        let payload = client.payload(height).await;
        let common = client.vid_common(height as u64).await;
        let VidCommon::V1(param) = &common else {
            panic!("test harness builds V1 blocks");
        };
        let Some(NsProof::V1(AvidMNsProof(mut inner))) =
            NsProof::new(&payload, &NsIndex::from(0), &common)
        else {
            panic!("a V1 block has a V1 proof");
        };

        let chunk = param.recovery_threshold * ELEM_BYTES;
        assert!(inner.ns_payload.len() > chunk);
        let forged = AvidMParam::new(2 * param.recovery_threshold, param.total_weights).unwrap();
        let mut padded = inner.ns_payload.clone();
        padded.push(1);
        padded.resize(padded.len().next_multiple_of(chunk), 0);
        let mut spliced = Vec::with_capacity(2 * padded.len());
        for piece in padded.chunks(chunk) {
            spliced.extend_from_slice(piece);
            spliced.resize(spliced.len() + chunk, 0);
        }
        let end = spliced.iter().rposition(|byte| *byte == 1).unwrap();
        spliced.truncate(end);
        inner.ns_payload = spliced;
        let proof = NamespaceProof::new(NsProof::V1(AvidMNsProof(inner)), VidCommon::V1(forged));

        let (contents, common) = proof.contents().unwrap();
        let (txs, _) = contents
            .verify(header.ns_table(), &header.payload_commitment(), common)
            .expect("the spliced payload matches the commitment under the forged param");
        assert_ne!(txs, vec![tx]);

        let err = proof
            .verify(&header, namespace, Some(param.total_weights))
            .unwrap_err();
        assert!(err.to_string().contains("stake table"), "{err:#}");
    }
}
