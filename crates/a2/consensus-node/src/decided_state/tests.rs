use std::{collections::HashSet, sync::Arc};

use alloy::primitives::{Address, U256};
use espresso_types::{ChainConfig, NodeState, ValidatedState, v0_4::Delta};
use jf_merkle_tree_compat::{
    AppendableMerkleTreeScheme, ForgetableMerkleTreeScheme, UniversalMerkleTreeScheme,
};
use versions::NEW_PROTOCOL_VERSION;

use super::*;

const A: RewardAccountV2 = RewardAccountV2(Address::repeat_byte(0xa));
const B: RewardAccountV2 = RewardAccountV2(Address::repeat_byte(0xb));

/// A validated leaf gets the frontier, the chain config and the reward balances it changed,
/// sorted by account.
#[tokio::test]
async fn carries_the_state_of_a_validated_leaf() {
    let (leaf0, s0) = genesis().await;
    let s1 = next(&s0, &leaf0, &[(B, 2), (A, 1)]);
    let leaf1 = child(&leaf0, &s1);

    let change = EspressoState
        .state(&leaf1, &entry(&leaf1, &s1, Some(&[B, A])))
        .expect("the state of a validated leaf");
    let config: ChainConfig = bincode::deserialize(&change.chain_config).unwrap();
    assert_eq!(
        config.commit(),
        leaf1.block_header().chain_config().commit()
    );
    // The frontier is the path to the parent block, the newest leaf of the block tree.
    let frontier: BlocksFrontier = bincode::deserialize(&change.frontier).unwrap();
    assert_eq!(frontier.elem(), Some(&leaf0.block_header().commit()));
    assert!(
        BlockMerkleTree::verify(
            leaf1.block_header().block_merkle_tree_root(),
            frontier.index(),
            &frontier
        )
        .unwrap()
        .is_ok()
    );
    assert_eq!(changes(&change), [(A, amount(1)), (B, amount(2))]);
}

/// A leaf validated against a state rebuilt from its parent's header, whose reward tree holds
/// only the accounts the leaf changed, still gets its changes.
#[tokio::test]
async fn carries_the_changes_from_a_partial_reward_tree() {
    let (leaf0, s0) = genesis().await;
    let s1 = next(&s0, &leaf0, &[(A, 1)]);
    let leaf1 = child(&leaf0, &s1);
    let mut s2 = next(&s1, &leaf1, &[(B, 3)]);
    s2.reward_merkle_tree_v2.forget(A).expect_ok().unwrap();
    let leaf2 = child(&leaf1, &s2);

    let change = EspressoState
        .state(&leaf2, &entry(&leaf2, &s2, Some(&[B])))
        .expect("the state of a validated leaf");
    assert_eq!(changes(&change), [(B, amount(3))]);
}

/// A state without its delta, as for a leaf this node did not validate, gives nothing.
#[tokio::test]
async fn carries_nothing_without_a_delta() {
    let (leaf0, s0) = genesis().await;
    let s1 = next(&s0, &leaf0, &[(A, 1)]);
    let leaf1 = child(&leaf0, &s1);
    assert_eq!(EspressoState.state(&leaf1, &entry(&leaf1, &s1, None)), None);
}

/// A state that is not the one the leaf's header commits to gives nothing.
#[tokio::test]
async fn carries_nothing_for_a_state_the_header_does_not_commit_to() {
    let (leaf0, s0) = genesis().await;
    let s1 = next(&s0, &leaf0, &[(A, 1)]);
    let leaf1 = child(&leaf0, &s1);
    let other = next(&s0, &leaf0, &[(A, 2)]);
    assert_eq!(
        EspressoState.state(&leaf1, &entry(&leaf1, &other, Some(&[A]))),
        None
    );
}

/// A state whose chain config or block tree is not the one the leaf's header commits to gives
/// nothing.
#[tokio::test]
async fn carries_nothing_for_another_chain_config_or_block_tree() {
    let (leaf0, s0) = genesis().await;
    let s1 = next(&s0, &leaf0, &[(A, 1)]);
    let leaf1 = child(&leaf0, &s1);

    let mut config = s1.chain_config.resolve().unwrap();
    config.base_fee = (config.base_fee.as_u64().unwrap() + 1).into();
    let other_config = ValidatedState {
        chain_config: config.into(),
        ..s1.clone()
    };
    assert_eq!(
        EspressoState.state(&leaf1, &entry(&leaf1, &other_config, Some(&[A]))),
        None
    );

    let mut other_tree = s1.clone();
    other_tree
        .block_merkle_tree
        .push(leaf1.block_header().commit())
        .unwrap();
    assert_eq!(
        EspressoState.state(&leaf1, &entry(&leaf1, &other_tree, Some(&[A]))),
        None
    );
}

/// A delta that lists an account the reward tree does not hold gives nothing.
#[tokio::test]
async fn carries_nothing_for_an_account_the_tree_lacks() {
    let (leaf0, s0) = genesis().await;
    let s1 = next(&s0, &leaf0, &[(A, 1), (B, 2)]);
    let mut partial = s1.clone();
    partial.reward_merkle_tree_v2.forget(B).expect_ok().unwrap();
    let leaf1 = child(&leaf0, &s1);
    assert_eq!(
        EspressoState.state(&leaf1, &entry(&leaf1, &partial, Some(&[A, B]))),
        None
    );
}

fn changes(change: &StateChange) -> Vec<(RewardAccountV2, RewardAmount)> {
    bincode::deserialize(&change.reward_changes).unwrap()
}

fn amount(n: u64) -> RewardAmount {
    RewardAmount(U256::from(n))
}

async fn genesis() -> (Leaf2, ValidatedState) {
    let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
    let state = ValidatedState {
        chain_config: instance.chain_config.into(),
        ..Default::default()
    };
    let leaf = Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await;
    (leaf, state)
}

/// The state after `parent`, with `balances` set.
fn next(
    state: &ValidatedState,
    parent: &Leaf2,
    balances: &[(RewardAccountV2, u64)],
) -> ValidatedState {
    let mut state = state.clone();
    state
        .block_merkle_tree
        .push(parent.block_header().commit())
        .unwrap();
    for (account, balance) in balances {
        state
            .reward_merkle_tree_v2
            .update(*account, amount(*balance))
            .unwrap();
    }
    state
}

/// A child of `parent` whose header commits to `state`.
fn child(parent: &Leaf2, state: &ValidatedState) -> Leaf2 {
    let mut leaf = parent.clone();
    let header = leaf.block_header_mut();
    *header.height_mut() += 1;
    *header.block_merkle_tree_root_mut() = state.block_merkle_tree.commitment();
    // The header's fields are private to espresso-types, so the root is set in its encoding.
    let mut encoded = serde_json::to_value(&*header).unwrap();
    let root = serde_json::to_value(state.reward_merkle_tree_v2.commitment()).unwrap();
    assert!(
        set_field(&mut encoded, "reward_merkle_tree_root", root),
        "expected a header with a v2 reward tree"
    );
    *header = serde_json::from_value(encoded).unwrap();
    leaf
}

/// Sets every field named `name` in `value`, returning whether there was one.
fn set_field(value: &mut serde_json::Value, name: &str, to: serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => {
            let mut found = false;
            for (key, field) in fields.iter_mut() {
                if key == name {
                    *field = to.clone();
                    found = true;
                } else {
                    found |= set_field(field, name, to.clone());
                }
            }
            found
        },
        serde_json::Value::Array(items) => items.iter_mut().fold(false, |found, item| {
            set_field(item, name, to.clone()) | found
        }),
        _ => false,
    }
}

fn entry(
    leaf: &Leaf2,
    state: &ValidatedState,
    changed: Option<&[RewardAccountV2]>,
) -> StateEntry<SeqTypes> {
    StateEntry {
        state: Arc::new(state.clone()),
        delta: changed.map(|accounts| {
            Arc::new(Delta {
                fees_delta: HashSet::new(),
                rewards_delta: accounts.iter().copied().collect(),
            })
        }),
        leaf: leaf.clone(),
    }
}
