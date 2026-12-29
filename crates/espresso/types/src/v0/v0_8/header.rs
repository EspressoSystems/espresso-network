use ark_serialize::CanonicalSerialize;
use committable::{Commitment, Committable, RawCommitmentBuilder};
use hotshot_types::data::VidCommitment;
use serde::{Deserialize, Serialize};

use super::{
    BlockMerkleCommitment, BuilderSignature, FeeInfo, FeeMerkleCommitment, L1BlockInfo,
    ResolvableChainConfig,
};
use crate::{
    Leaf2, NsTable, TimestampMillis,
    v0::impls::StakeTableHash,
    v0_3::RewardAmount,
    v0_4::RewardMerkleCommitmentV2,
    v0_5::{LeaderCounts, leader_counts_serde},
};

/// The V7 header plus `parent_leaf_commitment`.
///
/// The block Merkle tree commits to every header, so through this field a Merkle
/// path to a header also proves the leaf before it, without a certificate.
#[derive(Clone, Debug, Deserialize, Serialize, Hash, PartialEq, Eq)]
pub struct Header {
    /// A commitment to a ChainConfig or a full ChainConfig.
    pub(crate) chain_config: ResolvableChainConfig,
    pub(crate) height: u64,
    pub(crate) timestamp: u64,
    pub(crate) timestamp_millis: TimestampMillis,
    pub(crate) l1_head: u64,
    pub(crate) l1_finalized: Option<L1BlockInfo>,
    pub(crate) payload_commitment: VidCommitment,
    pub(crate) ns_table: NsTable,
    pub(crate) block_merkle_tree_root: BlockMerkleCommitment,
    pub(crate) fee_merkle_tree_root: FeeMerkleCommitment,
    pub(crate) fee_info: FeeInfo,
    pub(crate) builder_signature: Option<BuilderSignature>,
    pub(crate) reward_merkle_tree_root: RewardMerkleCommitmentV2,
    pub(crate) total_reward_distributed: RewardAmount,
    pub(crate) next_stake_table_hash: Option<StakeTableHash>,
    /// leader counts for the current epoch, indexed by validator position
    /// in the stake table. Fixed to [`MAX_VALIDATORS`](crate::v0_5::MAX_VALIDATORS)
    /// as the active validator set is capped at 100 validators.
    #[serde(with = "leader_counts_serde")]
    pub(crate) leader_counts: LeaderCounts,
    /// The commitment of the leaf at the previous height, all-zero at genesis.
    pub(crate) parent_leaf_commitment: Commitment<Leaf2>,
}

impl Committable for Header {
    fn commit(&self) -> Commitment<Self> {
        let mut bmt_bytes = vec![];
        self.block_merkle_tree_root
            .serialize_with_mode(&mut bmt_bytes, ark_serialize::Compress::Yes)
            .unwrap();
        let mut fmt_bytes = vec![];
        self.fee_merkle_tree_root
            .serialize_with_mode(&mut fmt_bytes, ark_serialize::Compress::Yes)
            .unwrap();

        let mut rwd_bytes = vec![];
        self.reward_merkle_tree_root
            .serialize_with_mode(&mut rwd_bytes, ark_serialize::Compress::Yes)
            .unwrap();

        let leader_counts_bytes: Vec<u8> = self
            .leader_counts
            .iter()
            .flat_map(|&count| count.to_le_bytes())
            .collect();

        let mut cb = RawCommitmentBuilder::new(&Self::tag())
            .field("chain_config", self.chain_config.commit())
            .u64_field("height", self.height)
            .u64_field("timestamp", self.timestamp)
            .u64_field("timestamp_millis", self.timestamp_millis.u64())
            .u64_field("l1_head", self.l1_head)
            .optional("l1_finalized", &self.l1_finalized)
            .constant_str("payload_commitment")
            .fixed_size_bytes(self.payload_commitment.as_ref())
            .field("ns_table", self.ns_table.commit())
            .var_size_field("block_merkle_tree_root", &bmt_bytes)
            .var_size_field("fee_merkle_tree_root", &fmt_bytes)
            .field("fee_info", self.fee_info.commit())
            .var_size_field("reward_merkle_tree_root", &rwd_bytes)
            .var_size_field(
                "total_reward_distributed",
                &self.total_reward_distributed.to_fixed_bytes(),
            )
            .var_size_field("leader_counts", &leader_counts_bytes);

        if let Some(next_stake_table_hash) = self.next_stake_table_hash {
            cb = cb.field("next_stake_table_hash", next_stake_table_hash);
        }

        cb.field("parent_leaf_commitment", self.parent_leaf_commitment)
            .finalize()
    }

    fn tag() -> String {
        crate::v0_1::Header::tag()
    }
}
