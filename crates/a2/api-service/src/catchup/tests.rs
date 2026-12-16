use std::sync::Arc;

use espresso_api::proto;
use espresso_types::Leaf2;
use hotshot_types::data::BlockNumber;
use prost::Message;
use store_api::{ITEMS_LIMIT, Parts, Store};
use store_service::LocalStore;

use super::{Catchup, LEAF_CHAIN_BYTES, encoded_size};
use crate::{
    repair::tests::cert2,
    tests::{item_at, memory_store},
};

/// A chain that fits comes whole, up to the leaf the earliest Certificate2 decides.
#[tokio::test]
async fn a_chain_that_fits_comes_whole() {
    let store = chain(3..=7, &[6]).await;
    assert_eq!(heights(&store, 3, LEAF_CHAIN_BYTES).await, [3, 4, 5, 6]);
    assert_eq!(heights(&store, 6, LEAF_CHAIN_BYTES).await, [6]);
}

/// A chain that does not fit keeps the leaves from its start that fit, and ends with the decided
/// leaf.
#[tokio::test]
async fn a_chain_that_does_not_fit_is_cut() {
    let store = chain(3..=7, &[7]).await;
    let stored = store.item(BlockNumber::new(3)).await.unwrap().unwrap();
    let leaf = encoded_size(&stored.proposal).unwrap();
    assert_eq!(heights(&store, 3, 3 * leaf).await, [3, 4, 7]);
    assert_eq!(heights(&store, 3, 3 * leaf - 1).await, [3, 7]);
    assert_eq!(
        heights(&store, 3, 0).await,
        [3, 7],
        "the first and the decided leaf always come"
    );
}

/// A leaf is measured at its size in a response, and a response gives back its leaves and
/// certificate.
#[tokio::test]
async fn a_leaf_is_measured_at_its_size_in_a_response() {
    let store = chain(3..=4, &[4]).await;
    let leaves = leaf_chain(&store, 3, LEAF_CHAIN_BYTES).await.unwrap();
    let certificate = cert2(&leaves[1], &[0]);
    let response = proto::CatchupLeafChainResponse::try_from((&leaves[..1], None)).unwrap();
    assert_eq!(response.encoded_len(), encoded_size(&leaves[0]).unwrap());

    let response =
        proto::CatchupLeafChainResponse::try_from((leaves.as_slice(), Some(&certificate))).unwrap();
    assert_eq!(response.decode_leaves().unwrap(), leaves);
    assert_eq!(response.decode_certificate().unwrap(), Some(certificate));
}

/// A chain longer than one read of the store comes whole if it fits, and is cut where it stops
/// fitting, also within a later read.
#[tokio::test]
async fn a_chain_longer_than_one_read_is_read_in_parts() {
    let last = 3 + 2 * ITEMS_LIMIT + 1;
    let store = chain(3..=last, &[last]).await;
    let whole: Vec<u64> = (3..=last).collect();
    assert_eq!(heights(&store, 3, LEAF_CHAIN_BYTES).await, whole);

    let stored = store.item(BlockNumber::new(3)).await.unwrap().unwrap();
    let leaf = encoded_size(&stored.proposal).unwrap();
    let between = ITEMS_LIMIT + 2;
    let cut: Vec<u64> = (3..=3 + between).chain([last]).collect();
    let max_bytes = (usize::try_from(between).unwrap() + 2) * leaf;
    assert_eq!(heights(&store, 3, max_bytes).await, cut);
}

/// A leaf the store lacks cuts the chain there.
#[tokio::test]
async fn a_missing_leaf_cuts_the_chain() {
    let store = chain([3, 4, 6, 7], &[7]).await;
    assert_eq!(heights(&store, 3, LEAF_CHAIN_BYTES).await, [3, 4, 7]);
}

/// A Certificate2 whose leaf the store lacks is passed over for a later one.
#[tokio::test]
async fn a_certificate_without_its_leaf_is_passed_over() {
    let store = chain([3, 4, 6], &[6]).await;
    let parts = Parts {
        cert2: Some(cert2(&item_at(5).await.proposal, &[0])),
        ..Default::default()
    };
    store.save_parts(BlockNumber::new(5), &parts).await.unwrap();
    assert_eq!(heights(&store, 3, LEAF_CHAIN_BYTES).await, [3, 4, 6]);
}

/// Without a Certificate2 from the height on, or without the leaf of the height, there is no
/// chain.
#[tokio::test]
async fn no_chain_without_a_certificate_or_the_first_leaf() {
    let store = chain([3, 5, 6], &[]).await;
    assert!(leaf_chain(&store, 3, LEAF_CHAIN_BYTES).await.is_err());
    let store = chain([3, 5, 6], &[6]).await;
    assert!(leaf_chain(&store, 4, LEAF_CHAIN_BYTES).await.is_err());
}

/// A store with the leaves of `heights`, and a Certificate2 deciding each of `decided`.
async fn chain(heights: impl IntoIterator<Item = u64>, decided: &[u64]) -> LocalStore {
    let store = memory_store();
    for height in heights {
        let item = item_at(height).await;
        let parts = Parts {
            cert2: decided
                .contains(&height)
                .then(|| cert2(&item.proposal, &[0])),
            ..Default::default()
        };
        store.save_block(&item, &parts).await.unwrap();
    }
    store
}

async fn leaf_chain(
    store: &LocalStore,
    height: u64,
    max_bytes: usize,
) -> anyhow::Result<Vec<Leaf2>> {
    let catchup = Catchup::new(Arc::new(store.clone()), None, 10);
    let (leaves, cert2) = catchup.leaf_chain(height, max_bytes).await?;
    assert_eq!(cert2.data.block_number, leaves.last().unwrap().height());
    Ok(leaves)
}

/// The heights of the leaf chain from `height` in at most `max_bytes`.
async fn heights(store: &LocalStore, height: u64, max_bytes: usize) -> Vec<u64> {
    let leaves = leaf_chain(store, height, max_bytes).await.unwrap();
    leaves.iter().map(Leaf2::height).collect()
}
