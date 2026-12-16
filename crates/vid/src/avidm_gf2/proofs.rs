//! This module implements encoding proofs for the Avid-M Scheme.

use std::ops::Range;

use jf_merkle_tree::MerkleTreeScheme;
use serde::{Deserialize, Serialize};

use crate::{
    VerificationResult, VidError, VidResult, VidScheme,
    avidm_gf2::{
        AvidmGf2Scheme, MerkleProof, MerkleTree,
        namespaced::{NsAvidmGf2Commit, NsAvidmGf2Common, NsAvidmGf2Scheme},
    },
};

/// A proof of a namespace payload.
/// It consists of the index of the namespace, the namespace payload, and a merkle proof
/// of the namespace payload against the namespaced VID commitment.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct NsProof {
    /// The index of the namespace.
    pub ns_index: usize,
    /// The namespace payload.
    #[serde(with = "base64_bytes")]
    pub ns_payload: Vec<u8>,
    /// The merkle proof of the namespace payload against the namespaced VID commitment.
    pub ns_proof: MerkleProof,
}

impl NsAvidmGf2Scheme {
    /// The byte range of the payload that the namespace at `ns_index` takes up.
    pub fn namespace_range(common: &NsAvidmGf2Common, ns_index: usize) -> VidResult<Range<usize>> {
        if common.ns_commits.len() != common.ns_lens().len() {
            return Err(VidError::Internal(anyhow::anyhow!(
                "Inconsistent common data"
            )));
        }
        if ns_index >= common.ns_lens().len() {
            return Err(VidError::IndexOutOfBound);
        }
        let start = common.ns_lens()[..ns_index].iter().sum::<usize>();
        Ok(start..start + common.ns_lens()[ns_index])
    }

    /// Generate a proof of inclusion for a namespace payload.
    pub fn namespace_proof(
        common: &NsAvidmGf2Common,
        payload: &[u8],
        ns_index: usize,
    ) -> VidResult<NsProof> {
        let range = Self::namespace_range(common, ns_index)?;
        let Some(ns_payload) = payload.get(range) else {
            return Err(VidError::Internal(anyhow::anyhow!(
                "Payload length is inconsistent with namespace lengths"
            )));
        };
        Self::namespace_proof_of(common, ns_payload.to_vec(), ns_index)
    }

    /// The proof of inclusion of `ns_payload`, the bytes of the namespace at `ns_index`, for a
    /// prover that read only those bytes of the payload.
    ///
    /// Only the length of `ns_payload` is checked, which catches a short read. Bytes read from
    /// the wrong place with the right length give a proof that fails verification.
    pub fn namespace_proof_of(
        common: &NsAvidmGf2Common,
        ns_payload: Vec<u8>,
        ns_index: usize,
    ) -> VidResult<NsProof> {
        if common.ns_commits.len() != common.ns_lens().len() {
            return Err(VidError::Internal(anyhow::anyhow!(
                "Inconsistent common data"
            )));
        }
        if ns_index >= common.ns_commits.len() {
            return Err(VidError::IndexOutOfBound);
        }
        if common.ns_lens()[ns_index] != ns_payload.len() {
            return Err(VidError::Internal(anyhow::anyhow!(
                "Namespace payload length is inconsistent with the namespace length"
            )));
        }
        Ok(NsProof {
            ns_index,
            ns_payload,
            ns_proof: Self::namespace_merkle_proof(common, ns_index)?,
        })
    }

    /// The Merkle proof of the namespace at `ns_index` against the namespaced VID commitment.
    ///
    /// It needs no payload bytes, for a prover that sends the namespace's bytes apart from it.
    pub fn namespace_merkle_proof(
        common: &NsAvidmGf2Common,
        ns_index: usize,
    ) -> VidResult<MerkleProof> {
        if ns_index >= common.ns_commits.len() {
            return Err(VidError::IndexOutOfBound);
        }
        let mt = MerkleTree::from_elems(None, common.ns_commits.iter().map(|c| c.commit))?;
        Ok(mt
            .lookup(ns_index as u64)
            .expect_ok()
            .expect("MT lookup shouldn't fail")
            .1)
    }

    /// Verify a namespace proof against a namespaced VID commitment.
    pub fn verify_namespace_proof(
        commit: &NsAvidmGf2Commit,
        common: &NsAvidmGf2Common,
        proof: &NsProof,
    ) -> VidResult<VerificationResult> {
        let ns_commit = AvidmGf2Scheme::commit(&common.param, &proof.ns_payload)?;
        Ok(MerkleTree::verify(
            &commit.commit,
            proof.ns_index as u64,
            &ns_commit.commit,
            &proof.ns_proof,
        )?)
    }
}

#[cfg(test)]
mod tests {
    use crate::avidm_gf2::{
        AvidmGf2Scheme,
        namespaced::{NsAvidmGf2Common, NsAvidmGf2Scheme},
    };

    #[test]
    fn test_ns_proof() {
        let param = AvidmGf2Scheme::setup(5usize, 10usize).unwrap();
        let payload = vec![1u8; 100];
        let ns_table = vec![(0..10), (10..21), (21..33), (33..48), (48..100)];
        let (commit, common) =
            NsAvidmGf2Scheme::commit(&param, &payload, ns_table.clone()).unwrap();

        for (i, _) in ns_table.iter().enumerate() {
            let proof = NsAvidmGf2Scheme::namespace_proof(&common, &payload, i).unwrap();
            assert!(
                NsAvidmGf2Scheme::verify_namespace_proof(&commit, &common, &proof)
                    .unwrap()
                    .is_ok()
            );
        }
        let mut proof = NsAvidmGf2Scheme::namespace_proof(&common, &payload, 1).unwrap();
        proof.ns_index = 0;
        assert!(
            NsAvidmGf2Scheme::verify_namespace_proof(&commit, &common, &proof)
                .unwrap()
                .is_err()
        );
        proof.ns_index = 1;
        proof.ns_payload[0] = 0u8;
        assert!(
            NsAvidmGf2Scheme::verify_namespace_proof(&commit, &common, &proof)
                .unwrap()
                .is_err()
        );
        proof.ns_index = 100;
        assert!(
            NsAvidmGf2Scheme::verify_namespace_proof(&commit, &common, &proof)
                .unwrap()
                .is_err()
        );
    }

    /// A proof built from only a namespace's bytes, read by its range, is the proof built from
    /// the whole payload.
    #[test]
    fn test_ns_proof_of_range() {
        let param = AvidmGf2Scheme::setup(5usize, 10usize).unwrap();
        let payload: Vec<u8> = (0..100).collect();
        let ns_table = vec![(0..10), (10..21), (21..33), (33..48), (48..100)];
        let (commit, common) =
            NsAvidmGf2Scheme::commit(&param, &payload, ns_table.clone()).unwrap();

        for (i, expected) in ns_table.iter().enumerate() {
            let range = NsAvidmGf2Scheme::namespace_range(&common, i).unwrap();
            assert_eq!(&range, expected);
            let proof =
                NsAvidmGf2Scheme::namespace_proof_of(&common, payload[range].to_vec(), i).unwrap();
            assert_eq!(
                proof,
                NsAvidmGf2Scheme::namespace_proof(&common, &payload, i).unwrap()
            );
            assert!(
                NsAvidmGf2Scheme::verify_namespace_proof(&commit, &common, &proof)
                    .unwrap()
                    .is_ok()
            );
        }
        assert!(NsAvidmGf2Scheme::namespace_range(&common, ns_table.len()).is_err());
        assert!(NsAvidmGf2Scheme::namespace_proof_of(&common, vec![], ns_table.len()).is_err());
        assert!(
            NsAvidmGf2Scheme::namespace_proof_of(&common, payload[10..20].to_vec(), 1).is_err(),
            "a short read"
        );
        assert!(
            NsAvidmGf2Scheme::namespace_proof_of(&common, payload[10..22].to_vec(), 1).is_err(),
            "a long read"
        );
        assert!(NsAvidmGf2Scheme::namespace_proof(&common, &payload[..99], 4).is_err());

        // More namespace lengths than commitments: both entry points refuse it.
        let mut inconsistent = common.clone();
        inconsistent.ns_commits.pop();
        assert!(NsAvidmGf2Scheme::namespace_proof(&inconsistent, &payload, 0).is_err());
        assert!(
            NsAvidmGf2Scheme::namespace_proof_of(&inconsistent, payload[0..10].to_vec(), 0)
                .is_err()
        );
    }

    /// The commitment does not bind the namespace lengths, so a common may carry any that do
    /// not overflow. Those that point past the payload give an error and no proof.
    #[test]
    fn test_ns_lens_past_the_payload() {
        let param = AvidmGf2Scheme::setup(5usize, 10usize).unwrap();
        let payload = vec![1u8; 100];
        let (commit, common) =
            NsAvidmGf2Scheme::commit(&param, &payload, vec![(0..10), (10..100)]).unwrap();
        let common = NsAvidmGf2Common::new(
            common.param.clone(),
            common.ns_commits.clone(),
            vec![usize::MAX - 10, 10],
        )
        .unwrap();
        assert!(NsAvidmGf2Scheme::is_consistent(&commit, &common));
        assert_eq!(common.payload_byte_len(), usize::MAX);

        assert_eq!(
            NsAvidmGf2Scheme::namespace_range(&common, 1).unwrap(),
            usize::MAX - 10..usize::MAX
        );
        assert!(NsAvidmGf2Scheme::namespace_proof(&common, &payload, 0).is_err());
        assert!(NsAvidmGf2Scheme::namespace_proof(&common, &payload, 1).is_err());
    }
}
