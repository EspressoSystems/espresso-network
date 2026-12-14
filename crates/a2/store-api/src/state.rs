//! The state of the chain after the newest heights, which the API services answer catchup from.
//!
//! The roots a header commits to fix the state after its block, but not what the state holds
//! under them. For each of the newest [`KEPT_STATES`] heights the store keeps a [`StateRow`] with
//! the frontier of the block tree and the chain config, and the reward balances at the heights
//! where they changed. The fee tree does not change under the new protocol, so the store keeps
//! one set of fee balances.

use espresso_types::{
    ChainConfig, FeeAccount, FeeAmount, v0_3::RewardAmount, v0_4::RewardAccountV2,
};
use hotshot_types::data::BlockNumber;
use serde::{Deserialize, Serialize};

use crate::BlocksFrontier;

/// How many of the newest heights the store keeps the state after.
pub const KEPT_STATES: u64 = 256;

/// Every reward balance of a state, by account.
pub type RewardBalances = Vec<(RewardAccountV2, RewardAmount)>;

/// Every fee balance of a state, by account.
pub type FeeBalances = Vec<(FeeAccount, FeeAmount)>;

/// What the state after a height holds besides the roots its header commits to, its reward
/// balances and its fee balances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRow {
    /// The frontier of the block Merkle tree, unless the tree is empty.
    pub frontier: Option<BlocksFrontier>,

    pub chain_config: ChainConfig,

    /// The height under which the store keeps the reward balances of the state: the first height
    /// whose state had them.
    pub rewards_at: BlockNumber,
}
