//! The v1 fee-state routes.

use alloy::primitives::Address;
use committable::Committable;
use espresso_api::v1::merklized_state::FeeStatePath;
use espresso_types::{FEE_MERKLE_TREE_HEIGHT, FeeAccount, FeeAmount, FeeMerkleTree, NodeState};
use hotshot_types::data::BlockNumber;
use jf_merkle_tree_compat::{
    LookupResult, MerkleCommitment, MerkleTreeScheme, UniversalMerkleTreeScheme,
    prelude::Sha3Digest,
};
use store_api::{StateRow, Store};

use super::{PREFIXES, V1Client, caught_up, get, serve, status};
use crate::tests::{item_at, memory_store};

/// Paths are cut from the tree of the fee balances the store keeps, for the heights and the
/// commitment of that tree, under each prefix, and a path to an account the tree lacks proves it
/// absent. Each path equals the tree's own and leads to the fee root. A height is a snapshot only
/// if the store keeps its state.
#[tokio::test]
async fn serves_the_paths_of_the_fee_balances_kept() {
    let store = memory_store();
    let balances: Vec<_> = (1..=5u8)
        .map(|n| (account(n), FeeAmount::from(100 * n as u64)))
        .collect();
    let tree = FeeMerkleTree::from_kv_set(FEE_MERKLE_TREE_HEIGHT, &balances).unwrap();
    let root = tree.commitment();
    // Heights 0 and 1 name another fee root, heights 2 to 4 the tree's. The store keeps no state
    // after height 4.
    let chain_config = NodeState::mock().chain_config;
    for height in 0..5 {
        let mut item = item_at(height).await;
        if height >= 2 {
            *item.proposal.block_header_mut().fee_merkle_tree_root_mut() = root;
        }
        item.cert1.data.leaf_commit = item.proposal.commit();
        store.save_block(&item, &Default::default()).await.unwrap();
        if height == 4 {
            continue;
        }
        let row = StateRow {
            frontier: None,
            chain_config,
        };
        store
            .save_state_row(BlockNumber::new(height), &row, None)
            .await
            .unwrap();
    }
    let base = serve(&store).await;
    caught_up(&base, 5).await;
    let latest = format!("v1/fee-state/fee-balance/latest/{}", account(1).0);
    assert_eq!(status(&base, &latest).await, 404);
    let path = format!("v1/fee-state/2/{}", account(1).0);
    assert_eq!(status(&base, &path).await, 404);
    let path = format!("v1/fee-state/commit/{root}/{}", account(1).0);
    assert_eq!(status(&base, &path).await, 404);
    store.save_fee_balances(&balances).await.unwrap();

    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for n in [1u8, 3, 5, 9] {
            let key = account(n).0;
            let expected = match tree.universal_lookup(account(n)) {
                LookupResult::Ok(_, path) | LookupResult::NotFound(path) => path,
                LookupResult::NotInMemory => unreachable!(),
            };
            let snapshots = [
                "fee-state/2".to_string(),
                "fee-state/3".to_string(),
                format!("fee-state/commit/{root}"),
            ];
            for snapshot in snapshots {
                let path = format!("{snapshot}/{key}");
                let read: FeeStatePath = get(&client, &path).await;
                let proven = match n <= 5 {
                    true => read
                        .verify_membership_proof::<Sha3Digest>(&root.digest())
                        .unwrap()
                        .is_ok(),
                    false => read
                        .verify_non_membership_proof::<Sha3Digest>(&root.digest())
                        .unwrap(),
                };
                assert!(proven, "{prefix}{path}");
                assert_eq!(read, expected, "{prefix}{path}");
            }
            let path = format!("fee-state/fee-balance/latest/{key}");
            let balance: Option<FeeAmount> = get(&client, &path).await;
            let expected = (n <= 5).then(|| FeeAmount::from(100 * n as u64));
            assert_eq!(balance, expected, "{prefix}{path}");
        }
        let height: u64 = get(&client, "fee-state/block-height").await;
        assert_eq!(height, 3, "{prefix}");
    }

    let other = FeeMerkleTree::from_kv_set(FEE_MERKLE_TREE_HEIGHT, &balances[1..]).unwrap();
    let key = account(1).0;
    let refusals = [
        (format!("1/{key}"), 404),
        (format!("4/{key}"), 404),
        (format!("10/{key}"), 404),
        (format!("commit/{}/{key}", other.commitment()), 404),
        (format!("commit/nonsense/{key}"), 400),
        ("2/nonsense".to_string(), 400),
        ("10/nonsense".to_string(), 400),
        ("fee-balance/latest/nonsense".to_string(), 400),
    ];
    for (path, code) in refusals {
        let url = format!("v1/fee-state/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }
}

/// The account of address `n`.
fn account(n: u8) -> FeeAccount {
    FeeAccount(Address::with_last_byte(n))
}
