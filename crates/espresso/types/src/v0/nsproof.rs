use hotshot_types::{
    data::{VidCommitment, VidCommon},
    vid::avidm::AvidMShare,
};
use serde::{Deserialize, Serialize};

use crate::{
    v0::{NamespaceId, NsIndex, NsPayload, NsTable, Payload, Transaction},
    v0_1::ADVZNsProof,
    v0_3::{AvidMIncorrectEncodingNsProof, AvidMNsProof},
    v0_6::AvidmGf2NsProof,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NamespaceProofQueryData {
    pub proof: Option<NsProof>,
    pub transactions: Vec<Transaction>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ADVZNamespaceProofQueryData {
    pub proof: Option<ADVZNsProof>,
    pub transactions: Vec<Transaction>,
}

/// Each variant represents a specific version of a namespace proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NsProof {
    /// V0 proof for ADVZ
    V0(ADVZNsProof),
    /// V1 proof for AvidM, contains only correct encoding proof
    V1(AvidMNsProof),
    /// Incorrect encoding proof for AvidM (only supported after API version 1.1)
    V1IncorrectEncoding(AvidMIncorrectEncodingNsProof),
    /// V2 proof for AvidmGf2
    V2(AvidmGf2NsProof),
}

impl NsProof {
    pub fn new(payload: &Payload, index: &NsIndex, common: &VidCommon) -> Option<NsProof> {
        match common {
            VidCommon::V0(common) => Some(NsProof::V0(ADVZNsProof::new(payload, index, common)?)),
            VidCommon::V1(common) => Some(NsProof::V1(AvidMNsProof::new(payload, index, common)?)),
            VidCommon::V2(common) => {
                Some(NsProof::V2(AvidmGf2NsProof::new(payload, index, common)?))
            },
        }
    }

    pub fn v1_1_new_with_incorrect_encoding(
        shares: &[AvidMShare],
        ns_table: &NsTable,
        index: &NsIndex,
        commit: &VidCommitment,
        common: &VidCommon,
    ) -> Option<NsProof> {
        match common {
            VidCommon::V1(common) => Some(NsProof::V1IncorrectEncoding(
                AvidMIncorrectEncodingNsProof::new(shares, ns_table, index, commit, common)?,
            )),
            _ => None,
        }
    }

    /// Verify the proof against the block's namespace table and payload commitment, returning the
    /// namespace's transactions and ID.
    ///
    /// `vid_total_weight` is the VID total weight of the block's stake table, as
    /// [`vid_total_weight`](hotshot_types::data::vid_disperse::vid_total_weight) computes it. A
    /// `common` whose parameters were not derived from it fails, since the commitment does not bind
    /// them and a proof can verify forged contents under parameters of the prover's choosing. So
    /// does a `common` that is not [consistent](VidCommon::is_consistent) with `commit`, or whose
    /// namespace lengths are not [those of `ns_table`](VidCommon::matches_ns_table).
    pub fn verify(
        &self,
        ns_table: &NsTable,
        commit: &VidCommitment,
        common: &VidCommon,
        vid_total_weight: usize,
    ) -> Option<(Vec<Transaction>, NamespaceId)> {
        if !common.matches_total_weight(vid_total_weight)
            || !common.is_consistent(commit)
            || !common.matches_ns_table(&ns_table.bytes)
        {
            return None;
        }
        match (self, common) {
            (Self::V0(proof), VidCommon::V0(common)) => proof.verify(ns_table, commit, common),
            (Self::V1(proof), VidCommon::V1(common)) => proof.verify(ns_table, commit, common),
            (Self::V1IncorrectEncoding(proof), VidCommon::V1(common)) => {
                proof.verify(ns_table, commit, common)
            },
            (Self::V2(proof), VidCommon::V2(_)) => proof.verify(ns_table, commit, common),
            _ => {
                tracing::error!("Incompatible version of VidCommon and NsProof.");
                None
            },
        }
    }

    pub fn export_all_txs(&self, ns_id: &NamespaceId) -> Vec<Transaction> {
        match self {
            Self::V0(proof) => proof.export_all_txs(ns_id),
            Self::V1(AvidMNsProof(proof)) => {
                NsPayload::from_bytes_slice(&proof.ns_payload).export_all_txs(ns_id)
            },
            Self::V1IncorrectEncoding(_) => vec![],
            Self::V2(AvidmGf2NsProof(proof)) => {
                NsPayload::from_bytes_slice(&proof.ns_payload).export_all_txs(ns_id)
            },
        }
    }
}
