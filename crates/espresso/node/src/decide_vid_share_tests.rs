#![cfg(test)]
//! A decide event from the consensus handle carries, for each decided leaf, this node's VID share
//! of the leaf's block in `LeafInfo::vid_share`.
//!
//! SQL and file system persistence rebuild `vid_share` from their own tables before the query
//! service reads it, so this checks the events as the handle emits them.

use std::time::Duration;

use espresso_types::{PubKey, SeqTypes, TEST_UPGRADE};
use futures::StreamExt;
use hotshot_types::data::{Leaf2, VidCommitment, VidDisperseShare};
use test_utils::reserve_tcp_port;

use crate::{
    api::{
        Options,
        test_helpers::{TestNetwork, TestNetworkConfigBuilder},
    },
    testing::{TestConfigBuilder, decided_leaves},
};

/// Decided leaves with a share to check before the test passes.
const SHARES_TO_CHECK: usize = 10;

/// Every share a decided leaf carries is this node's share of that leaf's block, and the decides
/// do carry shares.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn decided_leaves_carry_this_nodes_vid_share() {
    let port = reserve_tcp_port().expect("OS should have ephemeral ports available");
    let config = TestNetworkConfigBuilder::default()
        .api_config(Options::with_port(port))
        .network_config(TestConfigBuilder::default().build())
        .build();
    let network = TestNetwork::new(config, TEST_UPGRADE).await;
    let node_key = network.server.validator_config().public_key;
    let mut events = network.server.event_stream();

    let mut with_share = 0;
    let mut without_share = Vec::new();
    tokio::time::timeout(Duration::from_secs(300), async {
        while with_share < SHARES_TO_CHECK {
            let event = events.next().await.expect("event stream ended");
            let Some(leaf_infos) = decided_leaves(&event) else {
                continue;
            };
            for info in leaf_infos {
                // Genesis has no dispersal.
                if info.leaf.height() == 0 {
                    continue;
                }
                match &info.vid_share {
                    Some(share) => {
                        assert_share_of(share, &info.leaf, &node_key);
                        with_share += 1;
                    },
                    None => without_share.push(info.leaf.height()),
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{with_share} of {SHARES_TO_CHECK} decided leaves carried a VID share before the \
             timeout; leaves without one at heights {without_share:?}"
        )
    });
    tracing::info!(
        with_share,
        ?without_share,
        "checked the VID shares of decided leaves"
    );
    // A leaf adopted on its certificates before this node's share paired has
    // none, so a few are fine; a systematic loss is not.
    assert!(
        without_share.len() <= with_share,
        "more than half of the decided leaves carried no VID share: {with_share} with one, none \
         at heights {without_share:?}"
    );
}

/// `share` is `node_key`'s share of `leaf`'s block, and it verifies against the block's
/// commitment.
fn assert_share_of(share: &VidDisperseShare<SeqTypes>, leaf: &Leaf2<SeqTypes>, node_key: &PubKey) {
    let height = leaf.height();
    let VidDisperseShare::V2(share) = share else {
        panic!("leaf at height {height} carries a share of another VID version: {share:?}");
    };
    assert_eq!(
        &share.recipient_key, node_key,
        "leaf at height {height} carries another node's share"
    );
    assert_eq!(
        share.view_number,
        leaf.view_number(),
        "leaf at height {height} carries a share of another view"
    );
    assert_eq!(
        VidCommitment::V2(share.payload_commitment),
        leaf.payload_commitment(),
        "leaf at height {height} carries a share of another block"
    );
    assert!(
        share.is_consistent() && share.verify_with_verified_common(),
        "the share of the leaf at height {height} does not verify"
    );
}
