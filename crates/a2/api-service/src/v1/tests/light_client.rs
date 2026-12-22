//! The v1 light-client routes.

use std::{collections::HashMap, sync::Arc};

use committable::Committable;
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, Header, NamespaceId, NodeState, StakeTableState,
    Transaction, testing::TestValidator, v0_1::L1BlockInfo, v0_3::StakeTableEvent,
};
use hotshot_types::{
    data::{BlockNumber, EpochNumber},
    utils::{epoch_from_block_number, root_block_in_epoch},
};
use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
use light_client::consensus::{
    header::HeaderProof,
    leaf::{FinalityProof, LeafProof, LeafProofHint},
    namespace::NamespaceProof,
    payload::PayloadProof,
    quorum::{StakeTable, StakeTableQuorum},
};
use rand::{SeedableRng, rngs::StdRng};
use store_api::{Checkpoint, Parts, StateRow, Store};
use tagged_base64::TaggedBase64;

use super::{
    EPOCH_HEIGHT, PREFIXES, V1Client, caught_up, client_of, committee, get, namespace_transactions,
    network_config, save_mixed, serve, status,
};
use crate::{
    repair::tests::{cert2, chain_of},
    tests::{Block, item_at, memory_store},
};

/// Leaf proofs end at the earliest stored Certificate2 from the leaf on, or at a finalized height
/// the client names if no Certificate2 is closer, and verify against the stake table.
#[tokio::test]
async fn proves_leaves_by_certificate2_or_a_finalized_height() {
    let store = memory_store();
    let blocks = chain_of(9, |height| {
        Transaction::new(NamespaceId::from(1u32), vec![height as u8; 10])
    })
    .await;
    for block in &blocks {
        block.save(&store).await;
    }
    for decided in [3, 7] {
        let parts = Parts {
            cert2: Some(cert2(&blocks[decided].item.proposal, &[0, 1, 2])),
            ..Default::default()
        };
        store
            .save_parts(BlockNumber::new(decided as u64), &parts)
            .await
            .unwrap();
    }
    let base = serve(&store).await;
    caught_up(&base, 9).await;
    let entries = committee()
        .into_iter()
        .map(|peer| peer.stake_table_entry)
        .collect::<Vec<_>>();
    let table = Arc::new(StakeTable::from(entries));
    let quorum = StakeTableQuorum::new((table.clone(), table), EPOCH_HEIGHT);
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        for block in &blocks[..8] {
            let leaf = &block.item.proposal;
            let header = leaf.block_header();
            let height = header.height();
            let decided = if height <= 3 { 3 } else { 7 };
            let names = [
                height.to_string(),
                format!("hash/{}", leaf.commit()),
                format!("block-hash/{}", header.commit()),
                format!("payload-hash/{}", header.payload_commitment()),
            ];
            for name in names {
                let path = format!("light-client/leaf/{name}");
                let proof: LeafProof = get(&client, &path).await;
                let heights: Vec<_> = proof.leaves().iter().map(|leaf| leaf.height()).collect();
                assert_eq!(
                    heights,
                    (height..=decided).collect::<Vec<_>>(),
                    "{prefix}{path}"
                );
                assert!(matches!(proof.proof(), FinalityProof::NewProtocol { .. }));
                let proven = proof.verify(LeafProofHint::Quorum(&quorum)).await;
                assert_eq!(proven.unwrap().leaf(), leaf, "{prefix}{path}");
            }
        }
        // A finalized height closer than the Certificate2 is taken; a farther one is not.
        let proof: LeafProof = get(&client, "light-client/leaf/4/6").await;
        assert_eq!(proof.proof(), &FinalityProof::Assumption, "{prefix}");
        let hint = LeafProofHint::assumption(&blocks[6].item.proposal);
        let proven = proof.verify(hint).await.unwrap();
        assert_eq!(proven.leaf(), &blocks[4].item.proposal, "{prefix}");
        for path in ["light-client/leaf/1/6", "light-client/leaf/1/600"] {
            let proof: LeafProof = get(&client, path).await;
            let new_protocol = matches!(proof.proof(), FinalityProof::NewProtocol { .. });
            assert!(new_protocol, "{prefix}{path}");
        }
    }
    let refusals = [
        ("leaf/8", 404),
        ("leaf/9", 404),
        ("leaf/5/4", 400),
        ("leaf/hash/nonsense", 400),
    ];
    for (path, code) in refusals {
        let url = format!("v1/light-client/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }
}

/// A Certificate2 more than 500 leaves after a leaf proves nothing, and one that decides another
/// block of its height is an error.
#[tokio::test]
async fn refuses_leaf_proofs_without_a_fitting_certificate2() {
    let store = memory_store();
    let items = [item_at(0).await, item_at(502).await, item_at(600).await];
    for item in &items {
        store.save_block(item, &Parts::default()).await.unwrap();
    }
    let other = Block::new(600, 100, &namespace_transactions_at(600)).await;
    let decided = [(502, &items[1].proposal), (600, &other.item.proposal)];
    for (height, leaf) in decided {
        let parts = Parts {
            cert2: Some(cert2(leaf, &[0, 1, 2])),
            ..Default::default()
        };
        store
            .save_parts(BlockNumber::new(height), &parts)
            .await
            .unwrap();
    }
    let base = serve(&store).await;
    caught_up(&base, 601).await;
    for (path, code) in [("leaf/0", 404), ("leaf/502", 200), ("leaf/600", 500)] {
        let url = format!("v1/light-client/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }
}

/// Header proofs assembled from the frontiers the store keeps verify against the root's header,
/// for every height before it but 19, whose frontier the store lacks; those that need it are a
/// 404.
#[tokio::test]
async fn proves_headers_from_the_kept_frontiers() {
    let store = memory_store();
    let headers = save_tree_chain(&store, 30, 20).await;
    let base = serve(&store).await;
    caught_up(&base, 30).await;
    let client = client_of(&base);
    for root in [1u64, 2, 3, 4, 8, 9, 10, 26, 27, 28, 29] {
        let commitment = headers[root as usize].block_merkle_tree_root();
        for height in 0..root {
            if height == 19 {
                continue;
            }
            let path = format!("light-client/header/{root}/{height}");
            let proof: HeaderProof = get(&client, &path).await;
            assert_eq!(
                proof.verify(commitment).unwrap(),
                headers[height as usize],
                "{path}"
            );
        }
    }
    let header = &headers[5];
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let path = format!("light-client/header/9/hash/{}", header.commit());
        let proof: HeaderProof = get(&client, &path).await;
        let commitment = headers[9].block_merkle_tree_root();
        assert_eq!(&proof.verify(commitment).unwrap(), header, "{prefix}{path}");
        // Every header has the same payload, so its hash names the earliest.
        let path = format!(
            "light-client/header/9/payload-hash/{}",
            header.payload_commitment()
        );
        let proof: HeaderProof = get(&client, &path).await;
        assert_eq!(
            proof.verify(commitment).unwrap(),
            headers[0],
            "{prefix}{path}"
        );
    }
    let refusals = [
        ("header/3/3".to_string(), 400),
        ("header/3/5".to_string(), 400),
        ("header/40/1".to_string(), 404),
        ("header/9/hash/nonsense".to_string(), 400),
        // The frontier of leaf 19, kept after height 20, is missing.
        ("header/20/5".to_string(), 404),
        ("header/25/19".to_string(), 404),
    ];
    for (path, code) in refusals {
        let url = format!("v1/light-client/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }
    // Leaf 18 needs only frontiers the store keeps.
    let proof: HeaderProof = get(&client, "light-client/header/25/18").await;
    let commitment = headers[25].block_merkle_tree_root();
    assert_eq!(proof.verify(commitment).unwrap(), headers[18]);
}

/// Payload and namespace proofs, cut from whole blocks, verify against their headers.
#[tokio::test]
async fn proves_payloads_and_namespaces() {
    let store = memory_store();
    let blocks = save_mixed(&store, 3).await;
    let base = serve(&store).await;
    caught_up(&base, 3).await;
    let encoded = |namespaces: &[u64]| {
        let json = serde_json::to_vec(namespaces).unwrap();
        TaggedBase64::new("NS", &json).unwrap().to_string()
    };
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let mut singles = Vec::new();
        for block in &blocks {
            let header = block.item.proposal.block_header();
            let height = header.height();
            let path = format!("light-client/payload/{height}");
            let proof: PayloadProof = get(&client, &path).await;
            assert_eq!(
                proof.clone().verify(header).unwrap(),
                block.payload,
                "{prefix}{path}"
            );
            singles.push(proof);
            for namespace in [1u32, 2] {
                let path = format!("light-client/namespace/{height}/{namespace}");
                let proof: NamespaceProof = get(&client, &path).await;
                let id = NamespaceId::from(namespace);
                let expected = namespace_transactions(block, namespace);
                assert_eq!(
                    proof.verify(header, id).unwrap(),
                    expected,
                    "{prefix}{path}"
                );
            }
            let path = format!("light-client/namespace/{height}/3");
            let proof: NamespaceProof = get(&client, &path).await;
            let verified = proof.verify(header, NamespaceId::from(3u32));
            assert!(verified.unwrap().is_empty(), "{prefix}{path}");
        }
        let range: Vec<PayloadProof> = get(&client, "light-client/payload/0/3").await;
        assert_eq!(range, singles, "{prefix}");
        let ranges = client
            .post::<Vec<PayloadProof>>("light-client/payload/ranges")
            .body_json(&vec![0u64..1, 2..3])
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(ranges, [singles[0].clone(), singles[2].clone()], "{prefix}");

        let range: Vec<NamespaceProof> = get(&client, "light-client/namespace/0/3/2").await;
        for (block, proof) in blocks.iter().zip(&range) {
            let header = block.item.proposal.block_header();
            let verified = proof.verify(header, NamespaceId::from(2u32)).unwrap();
            assert_eq!(verified, namespace_transactions(block, 2), "{prefix}");
        }
        let path = format!("light-client/namespaces/1/3/{}", encoded(&[1, 3]));
        let maps: Vec<HashMap<u64, NamespaceProof>> = get(&client, &path).await;
        assert_eq!(maps.len(), 2, "{prefix}{path}");
        for (block, proofs) in blocks[1..].iter().zip(&maps) {
            let header = block.item.proposal.block_header();
            assert_eq!(
                proofs.keys().copied().collect::<Vec<_>>(),
                [1],
                "{prefix}{path}"
            );
            let verified = proofs[&1].verify(header, NamespaceId::from(1u32)).unwrap();
            assert_eq!(verified, namespace_transactions(block, 1), "{prefix}{path}");
        }
    }
    let wrong_tag = TaggedBase64::new("XX", b"[1]").unwrap().to_string();
    let refusals = [
        ("payload/3".to_string(), 404),
        ("payload/0/101".to_string(), 400),
        ("namespace/3/1".to_string(), 404),
        ("namespace/0/0/1".to_string(), 400),
        ("namespace/0/101/1".to_string(), 400),
        (format!("namespaces/0/1/{wrong_tag}"), 400),
        ("namespaces/0/1/nonsense".to_string(), 400),
    ];
    for (path, code) in refusals {
        let url = format!("v1/light-client/{path}");
        assert_eq!(status(&base, &url).await, code, "{path}");
    }
}

/// The stake table of an epoch is the events between the L1 blocks that the roots of the epochs
/// three and two before it finalized; those before the store's checkpoint are gone.
#[tokio::test]
async fn serves_the_stake_table_events_after_the_checkpoint() {
    let first = epoch_from_block_number(network_config().config.epoch_start_block, EPOCH_HEIGHT);
    let store = memory_store();
    // The root of epoch `k` finalizes L1 block `100 * k`.
    let newest_root = root_block_in_epoch(first + 3, EPOCH_HEIGHT);
    for height in 0..=newest_root {
        let mut item = item_at(height).await;
        let epoch =
            (first..=first + 3).find(|&epoch| root_block_in_epoch(epoch, EPOCH_HEIGHT) == height);
        if let Some(epoch) = epoch {
            *item.proposal.block_header_mut().l1_finalized_mut() = Some(L1BlockInfo {
                number: 100 * epoch,
                ..Default::default()
            });
            item.cert1.data.leaf_commit = item.proposal.commit();
        }
        store.save_block(&item, &Parts::default()).await.unwrap();
    }
    let mut rng = StdRng::seed_from_u64(7);
    let validators: Vec<_> = (0..4).map(|_| TestValidator::from_rng(&mut rng)).collect();
    let l1_blocks = [50, 100 * first, 100 * first + 50, 100 * (first + 1) + 50];
    let events: Vec<_> = l1_blocks
        .iter()
        .zip(&validators)
        .map(|(&block, validator)| ((block, 0), StakeTableEvent::RegisterV3(validator.into())))
        .collect();
    store
        .save_events(100 * (first + 2), events.clone())
        .await
        .unwrap();
    let base = serve(&store).await;
    caught_up(&base, newest_root + 1).await;
    let as_json = |events: &[(_, StakeTableEvent)]| {
        let events: Vec<_> = events.iter().map(|(_, event)| event).collect();
        serde_json::to_value(events).unwrap()
    };
    for prefix in PREFIXES {
        let client = V1Client::new(base.join(prefix).unwrap());
        let path = format!("light-client/stake-table/{}", first + 2);
        let read: serde_json::Value = get(&client, &path).await;
        assert_eq!(read, as_json(&events[..2]), "{prefix}{path}");
        let path = format!("light-client/stake-table/{}", first + 3);
        let read: serde_json::Value = get(&client, &path).await;
        assert_eq!(read, as_json(&events[2..3]), "{prefix}{path}");
    }
    let path = format!("light-client/stake-table/{}", first + 4);
    let read: serde_json::Value = get(&client_of(&base), &path).await;
    assert_eq!(read, as_json(&events[3..]), "{path}");
    // Epoch `first + 5` needs the events up to the root of `first + 3`, which the store lacks;
    // `first + 6` the root of `first + 4`.
    let refusals = [(first + 1, 400), (first + 5, 404), (first + 6, 404)];
    for (epoch, code) in refusals {
        let url = format!("v1/light-client/stake-table/{epoch}");
        assert_eq!(status(&base, &url).await, code, "{epoch}");
    }

    let checkpoint = Checkpoint::new(
        EpochNumber::new(first + 2),
        100 * first,
        StakeTableState::default(),
    );
    store.save_checkpoint(None, &checkpoint).await.unwrap();
    let url = format!("v1/light-client/stake-table/{}", first + 2);
    assert_eq!(status(&base, &url).await, 410);
    let client = client_of(&base);
    let path = format!("light-client/stake-table/{}", first + 3);
    let read: serde_json::Value = get(&client, &path).await;
    assert_eq!(read, as_json(&events[2..3]));
}

/// One transaction of namespace 1 at `height`.
fn namespace_transactions_at(height: u64) -> Vec<Transaction> {
    vec![Transaction::new(
        NamespaceId::from(1u32),
        vec![height as u8; 4],
    )]
}

/// Saves `count` blocks whose headers commit to a real block tree of the blocks before them, with
/// the state after each but `missing`, and returns their headers.
pub(super) async fn save_tree_chain(store: &impl Store, count: u64, missing: u64) -> Vec<Header> {
    let mut tree = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
    let chain_config = NodeState::mock().chain_config;
    let mut headers = Vec::new();
    for height in 0..count {
        let mut item = item_at(height).await;
        *item
            .proposal
            .block_header_mut()
            .block_merkle_tree_root_mut() = tree.commitment();
        item.cert1.data.leaf_commit = item.proposal.commit();
        store.save_block(&item, &Parts::default()).await.unwrap();
        if height != missing {
            let frontier = match height {
                0 => None,
                _ => Some(tree.lookup(height - 1).expect_ok().unwrap().1),
            };
            let row = StateRow {
                frontier,
                chain_config,
            };
            store
                .save_state_row(BlockNumber::new(height), &row, None)
                .await
                .unwrap();
        }
        let header = item.proposal.block_header().clone();
        tree.push(header.commit()).unwrap();
        headers.push(header);
    }
    headers
}
