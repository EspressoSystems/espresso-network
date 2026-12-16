//! What of the state after an Espresso block its decide log entry carries.
//!
//! A store serves state catchup for the blocks it holds. The header of a block commits to the
//! state after it, but holds only the roots of its Merkle trees and the commitment of the chain
//! config. So the entry carries what a node catching up needs besides: the frontier of the block
//! tree, the chain config, and the reward balances the block changed. The fee tree and the v1
//! reward tree never change under the new protocol, so their roots are enough.

use committable::Committable;
use espresso_types::{BlockMerkleTree, Leaf2, SeqTypes, v0_3::RewardAmount, v0_4::RewardAccountV2};
use hotshot_new_protocol::state::StateEntry;
use jf_merkle_tree_compat::MerkleTreeScheme;

use crate::{store::StateChange, writer::DecidedState};

type BlocksFrontier = <BlockMerkleTree as MerkleTreeScheme>::MembershipProof;

/// The [`DecidedState`] of Espresso blocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct EspressoState;

impl DecidedState<SeqTypes> for EspressoState {
    /// `None` also if the state does not match the leaf's header, or a part does not encode.
    fn state(&self, leaf: &Leaf2, entry: &StateEntry<SeqTypes>) -> Option<StateChange> {
        let header = leaf.block_header();
        let state = &entry.state;
        if state.block_merkle_tree.commitment() != header.block_merkle_tree_root() {
            return None;
        }
        let frontier: Option<BlocksFrontier> = match state.block_merkle_tree.num_leaves() {
            0 => None,
            leaves => Some(
                state
                    .block_merkle_tree
                    .lookup(leaves - 1)
                    .expect_ok()
                    .ok()?
                    .1,
            ),
        };
        let config = state
            .chain_config
            .resolve()
            .filter(|config| config.commit() == header.chain_config().commit())?;
        let tree = &state.reward_merkle_tree_v2;
        if header
            .reward_merkle_tree_root()
            .right()
            .is_some_and(|root| tree.commitment() != root)
        {
            return None;
        }
        let mut changes = entry
            .delta
            .as_ref()?
            .rewards_delta
            .iter()
            .map(|account| Some((*account, tree.lookup(*account).expect_ok().ok()?.0)))
            .collect::<Option<Vec<(RewardAccountV2, RewardAmount)>>>()?;
        changes.sort_by_key(|(account, _)| account.0);
        let encoded = (|| {
            anyhow::Ok(StateChange {
                frontier: frontier
                    .map(|frontier| bincode::serialize(&frontier))
                    .transpose()?
                    .unwrap_or_default(),
                chain_config: bincode::serialize(&config)?,
                reward_changes: bincode::serialize(&changes)?,
            })
        })();
        encoded
            .inspect_err(|err| {
                tracing::error!(%err, height = leaf.height(), "failed to encode a decided state")
            })
            .ok()
    }
}

#[cfg(test)]
mod tests;
