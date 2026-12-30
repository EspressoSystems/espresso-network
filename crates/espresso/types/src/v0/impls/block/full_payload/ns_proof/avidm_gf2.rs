//! This module contains the namespace proof implementation for the new AvidM scheme.

use hotshot_types::{
    data::{VidCommitment, VidCommon},
    vid::avidm_gf2::AvidmGf2Common,
};
use vid::avidm_gf2::namespaced::NsAvidmGf2Scheme;

use crate::{
    NamespaceId, NsIndex, NsPayload, NsTable, Payload, Transaction, v0_6::AvidmGf2NsProof,
};

impl AvidmGf2NsProof {
    pub fn new(
        payload: &Payload,
        index: &NsIndex,
        common: &AvidmGf2Common,
    ) -> Option<AvidmGf2NsProof> {
        let payload_byte_len = payload.byte_len();
        let index = index.0;
        let ns_table = payload.ns_table();
        let ns_table = ns_table
            .iter()
            .map(|index| ns_table.ns_range(&index, &payload_byte_len).0)
            .collect::<Vec<_>>();

        if index >= ns_table.len() {
            tracing::warn!("ns_index {:?} out of bounds", index);
            return None; // error: index out of bounds
        }

        if ns_table[index].is_empty() {
            None
        } else {
            match NsAvidmGf2Scheme::namespace_proof(common, &payload.raw_payload, index) {
                Ok(proof) => Some(AvidmGf2NsProof(proof)),
                Err(e) => {
                    tracing::error!("error generating namespace proof: {:?}", e);
                    None
                },
            }
        }
    }

    /// Unlike the ADVZ scheme, this function won't fail with a wrong `ns_table`.
    /// It only uses `ns_table` to get the namespace id.
    pub fn verify(
        &self,
        ns_table: &NsTable,
        commit: &VidCommitment,
        common: &VidCommon,
    ) -> Option<(Vec<Transaction>, NamespaceId)> {
        match (commit, common) {
            (VidCommitment::V2(commit), VidCommon::V2(common)) => {
                match NsAvidmGf2Scheme::verify_namespace_proof(commit, common, &self.0) {
                    Ok(Ok(_)) => {
                        let ns_id = ns_table.read_ns_id(&NsIndex(self.0.ns_index))?;
                        let ns_payload = NsPayload::from_bytes_slice(&self.0.ns_payload);
                        Some((ns_payload.export_all_txs(&ns_id), ns_id))
                    },
                    Ok(Err(_)) => None,
                    Err(e) => {
                        tracing::warn!("error verifying namespace proof: {:?}", e);
                        None
                    },
                }
            },
            _ => None,
        }
    }
}

/// Copied from ADVZNsProof tests.
#[cfg(test)]
mod tests {
    use futures::future;
    use hotshot_types::{
        data::{VidCommitment, VidCommon},
        traits::{BlockPayload, EncodeBytes},
        vid::avidm_gf2::{AvidmGf2Param, AvidmGf2Scheme, init_avidm_gf2_param},
    };

    use crate::{
        NsIndex, NsProof, Payload, v0::impls::block::test::ValidTest, v0_6::AvidmGf2NsProof,
    };

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn ns_proof_rejects_tampered_common() {
        const TOTAL_WEIGHT: usize = 10;

        let mut rng = jf_utils::test_rng();
        let test = ValidTest::from_tx_lengths(vec![vec![5, 8, 8], vec![7, 9, 11]], &mut rng);
        let block =
            Payload::from_transactions(&test.all_txs(), &Default::default(), &Default::default())
                .await
                .unwrap()
                .0;
        let payload_byte_len = block.byte_len();
        let ns_table = block.ns_table();
        let ns_ranges = ns_table
            .iter()
            .map(|index| ns_table.ns_range(&index, &payload_byte_len).0)
            .collect::<Vec<_>>();
        let param = init_avidm_gf2_param(TOTAL_WEIGHT).unwrap();
        let (commit, common) = AvidmGf2Scheme::commit(&param, &block.encode(), ns_ranges).unwrap();
        let commit = VidCommitment::V2(commit);
        let ns_index = ns_table.iter().next().unwrap();
        let proof = NsProof::new(&block, &ns_index, &VidCommon::V2(common.clone())).unwrap();
        assert!(
            proof
                .verify(
                    ns_table,
                    &commit,
                    &VidCommon::V2(common.clone()),
                    TOTAL_WEIGHT
                )
                .is_some()
        );

        let mut other_ns_commits = common.clone();
        other_ns_commits.ns_commits.swap(0, 1);
        let mut other_ns_lens = common;
        assert_ne!(other_ns_lens.ns_lens[0], other_ns_lens.ns_lens[1]);
        other_ns_lens.ns_lens.swap(0, 1);
        for tampered in [other_ns_commits, other_ns_lens] {
            assert!(
                proof
                    .verify(ns_table, &commit, &VidCommon::V2(tampered), TOTAL_WEIGHT)
                    .is_none()
            );
        }
    }

    #[test_log::test(tokio::test(flavor = "multi_thread"))]
    async fn ns_proof() {
        let test_cases = vec![
            vec![
                vec![5, 8, 8],
                vec![7, 9, 11],
                vec![10, 5, 8],
                vec![7, 8, 9],
                vec![],
            ],
            vec![vec![1, 2, 3], vec![4, 5, 6]],
            vec![],
        ];

        let mut rng = jf_utils::test_rng();
        let mut tests = ValidTest::many_from_tx_lengths(test_cases, &mut rng);

        let param = AvidmGf2Param::new(5usize, 10usize).unwrap();

        struct BlockInfo {
            block: Payload,
            vid_commit: VidCommitment,
            vid_common: VidCommon,
            ns_proofs: Vec<AvidmGf2NsProof>,
        }

        let blocks: Vec<BlockInfo> = future::join_all(tests.iter().map(|t| async {
            let block =
                Payload::from_transactions(&t.all_txs(), &Default::default(), &Default::default())
                    .await
                    .unwrap()
                    .0;
            let payload_byte_len = block.byte_len();
            let ns_table = block.ns_table();
            let ns_table = ns_table
                .iter()
                .map(|index| ns_table.ns_range(&index, &payload_byte_len).0)
                .collect::<Vec<_>>();
            let (vid_commit, vid_common) =
                AvidmGf2Scheme::commit(&param, &block.encode(), ns_table).unwrap();
            let ns_proofs: Vec<AvidmGf2NsProof> = block
                .ns_table()
                .iter()
                .map(|ns_index| AvidmGf2NsProof::new(&block, &ns_index, &vid_common).unwrap())
                .collect();
            BlockInfo {
                block,
                vid_commit: VidCommitment::V2(vid_commit),
                vid_common: VidCommon::V2(vid_common),
                ns_proofs,
            }
        }))
        .await;

        // sanity: verify all valid namespace proofs
        for (
            BlockInfo {
                block,
                vid_commit,
                vid_common,
                ns_proofs,
            },
            test,
        ) in blocks.iter().zip(tests.iter_mut())
        {
            for ns_proof in ns_proofs.iter() {
                let ns_id = block
                    .ns_table()
                    .read_ns_id(&NsIndex(ns_proof.0.ns_index))
                    .unwrap();
                let txs = test
                    .nss
                    .remove(&ns_id)
                    .unwrap_or_else(|| panic!("namespace {ns_id} missing from test"));

                // verify ns_proof
                let (ns_proof_txs, ns_proof_ns_id) = ns_proof
                    .verify(block.ns_table(), vid_commit, vid_common)
                    .unwrap_or_else(|| panic!("namespace {ns_id} proof verification failure"));

                assert_eq!(ns_proof_ns_id, ns_id);
                assert_eq!(ns_proof_txs, txs);
            }
        }

        assert!(blocks.len() >= 2, "need at least 2 test_cases");

        let ns_proof_0_0 = &blocks[0].ns_proofs[0];
        let ns_table_0 = blocks[0].block.ns_table();
        let ns_table_1 = blocks[1].block.ns_table();
        let vid_commit_1 = &blocks[1].vid_commit;
        let vid_common_0 = &blocks[0].vid_common;
        let vid_common_1 = &blocks[1].vid_common;

        // mix and match ns_table, vid_commit, vid_common
        {
            // wrong vid commitment
            assert!(
                ns_proof_0_0
                    .verify(ns_table_0, vid_commit_1, vid_common_0)
                    .is_none()
            );

            // wrong ns_proof
            assert!(
                ns_proof_0_0
                    .verify(ns_table_1, vid_commit_1, vid_common_1)
                    .is_none()
            );
        }
    }
}
