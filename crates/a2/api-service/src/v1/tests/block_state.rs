//! The v1 block-state routes.

use committable::Committable;
use espresso_api::v1::merklized_state::BlockStatePath;
use espresso_types::{BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree};
use jf_merkle_tree_compat::{
    AppendableMerkleTreeScheme, MerkleCommitment, MerkleTreeScheme,
    internal::MerkleNode,
    prelude::{SHA3MerkleTree, Sha3Digest},
};

use super::{
    PREFIXES, V1Client, caught_up, client_of, get, light_client::save_tree_chain, serve, status,
};
use crate::tests::memory_store;

/// Paths assembled from the frontiers the store keeps equal those of the whole tree, by height
/// and by commitment, under each prefix. A key the tree lacks gets the path that proves it
/// absent, empty below the lowest node with a leaf under it.
///
/// The tree's own lookups leave branch values at the default, where a2 fills them in as
/// `espresso-node` does, so the test clears them before comparing.
#[tokio::test]
async fn serves_the_paths_the_block_tree_gives() {
    let store = memory_store();
    // The state after height 20, the frontier of leaf 19, is missing.
    let headers = save_tree_chain(&store, 30, 20).await;
    let base = serve(&store).await;
    caught_up(&base, 30).await;
    let client = client_of(&base);
    for root in [0usize, 1, 2, 3, 4, 8, 9, 10, 26, 27, 28, 29] {
        // The whole tree, which keeps every leaf, unlike the block tree's light form.
        let mut tree = SHA3MerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
        for header in &headers[..root] {
            tree.push(header.commit()).unwrap();
        }
        assert_eq!(tree.commitment(), headers[root].block_merkle_tree_root());
        for key in (0..root as u64).filter(|&key| key != 19) {
            let path = format!("block-state/{root}/{key}");
            let read: BlockStatePath = get(&client, &path).await;
            let (_, expected) = tree.lookup(key).expect_ok().unwrap();
            let top = read.proof.last().unwrap().value();
            assert_eq!(top, tree.commitment().digest(), "{path}");
            assert_eq!(without_branch_values(read), expected, "{path}");
        }
        let absent = [
            root as u64,
            root as u64 + 1,
            8,
            26,
            27,
            100,
            3u64.pow(32) - 1,
        ];
        for key in absent.into_iter().filter(|&key| key >= root as u64) {
            let path = format!("block-state/{root}/{key}");
            let read: BlockStatePath = get(&client, &path).await;
            assert_eq!(read.pos, key, "{path}");
            let digest = tree.commitment().digest();
            let proven = read.verify_non_membership_proof::<Sha3Digest>(&digest);
            assert!(proven.unwrap(), "{path}");
            for (level, node) in read.proof.iter().enumerate() {
                let first = key / 3u64.pow(level as u32) * 3u64.pow(level as u32);
                let empty = matches!(node, MerkleNode::Empty);
                assert_eq!(empty, first >= root as u64, "{path} at level {level}");
            }
        }
    }
    let commitment = headers[9].block_merkle_tree_root();
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let by_height: BlockStatePath = get(&client, "block-state/9/4").await;
        let path = format!("block-state/commit/{commitment}/4");
        let by_commit: BlockStatePath = get(&client, &path).await;
        assert_eq!(by_commit, by_height, "{prefix}{path}");
        let by_height: BlockStatePath = get(&client, "block-state/9/20").await;
        let path = format!("block-state/commit/{commitment}/20");
        let by_commit: BlockStatePath = get(&client, &path).await;
        assert_eq!(by_commit, by_height, "{prefix}{path}");
        let height: u64 = get(&client, "block-state/block-height").await;
        assert_eq!(height, 29, "{prefix}");
    }

    // A tree of as many leaves as the header of 9 commits to, but other ones.
    let mut other = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
    for header in &headers[1..10] {
        other.push(header.commit()).unwrap();
    }
    // A tree of more leaves than there are headers.
    let mut longer = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
    for _ in 0..40 {
        longer.push(headers[0].commit()).unwrap();
    }
    let refusals = [
        (format!("commit/{}/4", other.commitment()), 404),
        (format!("commit/{}/4", longer.commitment()), 404),
        ("commit/nonsense/4".to_string(), 400),
        ("40/1".to_string(), 404),
        ("25/19".to_string(), 404),
        ("9/nonsense".to_string(), 400),
        (format!("9/{}", 3u64.pow(32)), 400),
    ];
    for (path, code) in refusals {
        let url = format!("v1/block-state/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }
}

/// `path` with every branch's value the default, as the tree's own lookups give it.
fn without_branch_values(mut path: BlockStatePath) -> BlockStatePath {
    for node in &mut path.proof {
        if let MerkleNode::Branch { value, .. } = node {
            *value = Default::default();
        }
    }
    path
}
