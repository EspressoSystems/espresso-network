//! The state of the chain after each height, which the API services answer catchup from.
//!
//! The roots a header commits to fix the state after its block, but not what the state holds
//! under them. For each height it follows, the store keeps a [`StateRow`] with the frontier of
//! the block tree and the chain config, and the reward balances the height changed, which
//! consensus sends. From time to time it also keeps every reward balance, as a
//! [`RewardWrite::All`]; the balances after a height are the latest such copy at or before it,
//! with the changes since applied. The fee tree does not change under the new protocol, so the store keeps one set of
//! fee balances. The store keeps the state of the heights it keeps, and prunes it with them.

use espresso_types::{
    ChainConfig, FeeAccount, FeeAmount, v0_3::RewardAmount, v0_4::RewardAccountV2,
};
use serde::{Deserialize, Serialize};

use crate::BlocksFrontier;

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
}

/// The reward balances a [`StateRow`] is stored with.
///
/// A writer stores every balance once the changes since it last did add up to as many balances as
/// there are, so the balances stored and those a read applies stay within twice that number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RewardWrite {
    /// The balances that differ from those after the height before, whose state the store keeps.
    Changes(RewardBalances),

    /// Every balance.
    All(RewardBalances),
}

/// The reward balances after a height, as the store rebuilds them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRewards {
    /// Every balance, by account.
    pub balances: RewardBalances,

    /// How many changed balances the store applied to the latest copy of every balance.
    pub changes: u64,
}
