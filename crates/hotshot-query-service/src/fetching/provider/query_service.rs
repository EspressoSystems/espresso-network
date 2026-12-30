// Copyright (c) 2022 Espresso Systems (espressosys.com)
// This file is part of the HotShot Query Service library.
//
// This program is free software: you can redistribute it and/or modify it under the terms of the GNU
// General Public License as published by the Free Software Foundation, either version 3 of the
// License, or (at your option) any later version.
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
// even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
// General Public License for more details.
// You should have received a copy of the GNU General Public License along with this program. If not,
// see <https://www.gnu.org/licenses/>.

use std::{collections::HashSet, fmt::Debug, ops::Range};

use anyhow::{Context, ensure};
use async_trait::async_trait;
use futures::{TryFutureExt, future::try_join_all};
use hotshot_types::{data::VidCommon, traits::node_implementation::NodeType};
use http_client::{Client, Url, WireVersion};
use serde::de::DeserializeOwned;

use super::Provider;
use crate::{
    Error, Payload,
    availability::{BlockQueryData, Certificate2, LeafQueryData, VidCommonQueryData},
    fetching::{
        NonEmptyRange,
        request::{
            BlockRangeRequest, BlockRangesRequest, BlockRangesResponse, Certificate2Request,
            LeafRangeRequest, LeafRangesRequest, LeafRequest, PayloadRequest,
            VidCommonRangeRequest, VidCommonRangesRequest, VidCommonRequest,
        },
    },
    types::HeightIndexed,
};

/// Data availability provider backed by another instance of this query service.
///
/// This fetcher implements the [`Provider`] interface by querying the REST API provided by another
/// instance of this query service to try and retrieve missing objects.
///
/// This provider trusts the external query service is connected to: it does not verify the
/// responses it receives. Instantiating this provider adds a trust assumption not only on the
/// external service, but on the correctness of this node's local TLS configuration, etc.: anything
/// needed to ensure that the HTTP client is connected to the intended, trusted server.
///
/// To avoid adding additional trust dependencies, do not use this provider; instead, use a provider
/// implementation that verifies the data it receives, for example using a light client for the
/// protocol.
#[derive(Clone, Debug)]
pub struct TrustedQueryServiceProvider {
    // All peers frame at `WireVersion` (VBS 0.1); the API's own version lives in the URL.
    client: Client<Error, WireVersion>,
}

impl TrustedQueryServiceProvider {
    pub fn new(url: Url) -> Self {
        Self {
            client: Client::new(url),
        }
    }
}

impl TrustedQueryServiceProvider {
    pub async fn fetch_payload<Types: NodeType>(
        &self,
        req: PayloadRequest,
    ) -> anyhow::Result<Payload<Types>> {
        let block = self
            .client
            .get::<BlockQueryData<Types>>(&format!("availability/block/payload-hash/{}", req.0))
            .send()
            .await
            .context("fetching block")?;

        Ok(block.payload)
    }

    pub async fn fetch_payload_range<Types: NodeType>(
        &self,
        req: BlockRangeRequest,
    ) -> anyhow::Result<NonEmptyRange<BlockQueryData<Types>>> {
        let blocks = self
            .client
            .get::<NonEmptyRange<BlockQueryData<Types>>>(&format!(
                "availability/block/{}/{}",
                req.start, req.end
            ))
            .send()
            .await
            .context("fetching blocks")?;

        ensure!(
            blocks.start() == req.start && blocks.end() == req.end,
            "wrong block range ({}..{})",
            blocks.start(),
            blocks.end()
        );

        Ok(blocks)
    }

    fn handle_result<R: Debug, T>(&self, req: R, res: anyhow::Result<T>) -> Option<T> {
        match res {
            Ok(res) => Some(res),
            Err(err) => {
                tracing::warn!(upstream = %self.client.base_url(), ?req, "failed to fetch: {err:#}");
                None
            },
        }
    }
}

#[async_trait]
impl<Types> Provider<Types, PayloadRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: PayloadRequest) -> Option<Payload<Types>> {
        self.handle_result(req, self.fetch_payload::<Types>(req).await)
    }
}

#[async_trait]
impl<Types> Provider<Types, BlockRangeRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: BlockRangeRequest) -> Option<NonEmptyRange<BlockQueryData<Types>>> {
        self.handle_result(req, self.fetch_payload_range::<Types>(req).await)
    }
}

impl TrustedQueryServiceProvider {
    pub async fn fetch_leaf<Types: NodeType>(
        &self,
        req: LeafRequest,
    ) -> anyhow::Result<LeafQueryData<Types>> {
        let leaf = self
            .client
            .get::<LeafQueryData<Types>>(&format!("availability/leaf/{}", req.height))
            .send()
            .await
            .context("fetching leaf")?;

        ensure!(
            leaf.height() == req.height,
            "received leaf with the wrong height ({})",
            leaf.height(),
        );

        Ok(leaf)
    }

    pub async fn fetch_leaf_range<Types: NodeType>(
        &self,
        req: LeafRangeRequest,
    ) -> anyhow::Result<NonEmptyRange<LeafQueryData<Types>>> {
        let leaves = self
            .client
            .get::<NonEmptyRange<LeafQueryData<Types>>>(&format!(
                "availability/leaf/{}/{}",
                req.start, req.end
            ))
            .send()
            .await
            .context("fetching leaf chain")?;

        ensure!(
            leaves.start() == req.start && leaves.end() == req.end,
            "server returned wrong range of leaves ({}..{})",
            leaves.start(),
            leaves.end()
        );

        Ok(leaves)
    }
}

#[async_trait]
impl<Types> Provider<Types, LeafRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: LeafRequest) -> Option<LeafQueryData<Types>> {
        self.handle_result(req, self.fetch_leaf(req).await)
    }
}

#[async_trait]
impl<Types> Provider<Types, LeafRangeRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: LeafRangeRequest) -> Option<NonEmptyRange<LeafQueryData<Types>>> {
        self.handle_result(req, self.fetch_leaf_range(req).await)
    }
}

impl TrustedQueryServiceProvider {
    /// Fetch a cert2 from a peer at the given height.
    pub async fn fetch_cert2<Types: NodeType>(
        &self,
        height: u64,
    ) -> anyhow::Result<Certificate2<Types>> {
        let cert2: Certificate2<Types> = self
            .client
            .get(&format!("availability/cert2/{height}"))
            .send()
            .await
            .context("fetching cert2")?;

        ensure!(
            cert2.data.block_number == height,
            "received cert2 with the wrong height ({})",
            cert2.data.block_number,
        );

        Ok(cert2)
    }
}

#[async_trait]
impl<Types> Provider<Types, Certificate2Request> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: Certificate2Request) -> Option<Option<Certificate2<Types>>> {
        // A found cert2 is `Some(Some(_))`; a 404 (or other error) is `None`, which `any_fetch`
        // skips so it tries the next provider instead of resolving as absent.
        self.handle_result(req, self.fetch_cert2(req.height).await.map(Some))
    }
}

impl TrustedQueryServiceProvider {
    pub async fn fetch_vid_common<Types: NodeType>(
        &self,
        req: VidCommonRequest,
    ) -> anyhow::Result<VidCommon> {
        let res = self
            .client
            .get::<VidCommonQueryData<Types>>(&format!(
                "availability/vid/common/payload-hash/{}",
                req.0
            ))
            .send()
            .await
            .context("fetching VID common")?;

        Ok(res.common)
    }

    async fn fetch_vid_common_range_with_fallback<Types: NodeType>(
        &self,
        start: u64,
        end: u64,
    ) -> anyhow::Result<NonEmptyRange<VidCommonQueryData<Types>>> {
        let res = self
            .client
            .get::<NonEmptyRange<VidCommonQueryData<Types>>>(&format!(
                "availability/vid/common/{start}/{end}",
            ))
            .send()
            .await;
        match res {
            Ok(common) => Ok(common),
            Err(Error::Custom { message, .. }) if message.contains("No route matches") => {
                // Old versions of the upstream query service do not support the ranged VID common
                // endpoint. Fall back to fetching each object individually.
                tracing::info!(
                    start,
                    end,
                    "server does not support ranged VID fetching, falling back to individual \
                     fetches"
                );
                let common = try_join_all((start..end).map(|i| {
                    self.client
                        .get::<VidCommonQueryData<Types>>(&format!("availability/vid/common/{i}"))
                        .send()
                        .map_err(move |err| {
                            anyhow::Error::new(err).context(format!("fetching VID common {i}"))
                        })
                }))
                .await?;
                NonEmptyRange::new(common)
                    .context("converting individually fetched VID common into range")
            },
            Err(err) => Err(err).context("fetching VID common range"),
        }
    }

    /// Ask the peer for the objects in `ranges`, in one request.
    ///
    /// A peer answers a ranges request with only what it holds, so the response is checked here the way the
    /// range fetches check their bounds: an incomplete answer is an error, which sends the caller
    /// to the per-range fallback rather than resolving a fetch that is still missing heights.
    async fn fetch_ranges<T: DeserializeOwned + HeightIndexed>(
        &self,
        route: &str,
        ranges: &[Range<u64>],
    ) -> anyhow::Result<Vec<T>> {
        let objs: Vec<T> = self
            .client
            .post(route)
            .body_binary(&ranges)?
            .send()
            .await
            .context("fetching ranges")?;

        // Check the response the way the range fetches check their bounds. It must cover every
        // height asked for, or the caller falls back to the per-range endpoints, and it must
        // contain nothing else, so a peer cannot use a ranges response to write objects we never requested.
        let fetched = objs.iter().map(|obj| obj.height()).collect::<HashSet<_>>();
        ensure!(
            ranges
                .iter()
                .flat_map(|range| range.clone())
                .all(|height| fetched.contains(&height)),
            "server returned {} of the objects in {} requested ranges",
            objs.len(),
            ranges.len()
        );
        ensure!(
            fetched
                .iter()
                .all(|height| ranges.iter().any(|range| range.contains(height))),
            "server returned objects outside the requested ranges"
        );

        Ok(objs)
    }

    pub async fn fetch_vid_common_range<Types: NodeType>(
        &self,
        req: VidCommonRangeRequest,
    ) -> anyhow::Result<NonEmptyRange<VidCommonQueryData<Types>>> {
        let common = self
            .fetch_vid_common_range_with_fallback(req.start, req.end)
            .await?;

        ensure!(
            common.start() == req.start && common.end() == req.end,
            "server returned wrong VID common ({}..{})",
            common.start(),
            common.end()
        );

        Ok(common)
    }
}

#[async_trait]
impl<Types> Provider<Types, VidCommonRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: VidCommonRequest) -> Option<VidCommon> {
        self.handle_result(req, self.fetch_vid_common::<Types>(req).await)
    }
}

#[async_trait]
impl<Types> Provider<Types, VidCommonRangeRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(
        &self,
        req: VidCommonRangeRequest,
    ) -> Option<NonEmptyRange<VidCommonQueryData<Types>>> {
        self.handle_result(req, self.fetch_vid_common_range::<Types>(req).await)
    }
}

#[async_trait]
impl<Types> Provider<Types, LeafRangesRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: LeafRangesRequest) -> Option<Vec<LeafQueryData<Types>>> {
        let route = "availability/leaf/ranges";
        match self.fetch_ranges(route, &req.0).await {
            Ok(leaves) => Some(leaves),
            Err(err) => {
                let ranges = req.0.iter().map(|range| {
                    self.fetch_leaf_range::<Types>(LeafRangeRequest {
                        start: range.start,
                        end: range.end,
                    })
                });
                self.handle_result(route, fall_back(err, ranges).await)
            },
        }
    }
}

#[async_trait]
impl<Types> Provider<Types, BlockRangesRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: BlockRangesRequest) -> Option<BlockRangesResponse<Types>> {
        // One range is a range fetch, and that endpoint is a cacheable GET.
        if let [range] = req.0.as_slice() {
            let req = BlockRangeRequest {
                start: range.start,
                end: range.end,
            };
            let blocks = self.handle_result(req, self.fetch_payload_range(req).await)?;
            return Some(BlockRangesResponse {
                blocks: blocks.into_iter().collect(),
                vid_common: vec![],
            });
        }

        let route = "availability/block/ranges";
        let blocks = match self.fetch_ranges(route, &req.0).await {
            Ok(blocks) => Some(blocks),
            Err(err) => {
                let ranges = req.0.iter().map(|range| {
                    self.fetch_payload_range::<Types>(BlockRangeRequest {
                        start: range.start,
                        end: range.end,
                    })
                });
                self.handle_result(route, fall_back(err, ranges).await)
            },
        }?;
        Some(BlockRangesResponse {
            blocks,
            vid_common: vec![],
        })
    }
}

#[async_trait]
impl<Types> Provider<Types, VidCommonRangesRequest> for TrustedQueryServiceProvider
where
    Types: NodeType,
{
    async fn fetch(&self, req: VidCommonRangesRequest) -> Option<Vec<VidCommonQueryData<Types>>> {
        let route = "availability/vid/common/ranges";
        match self.fetch_ranges(route, &req.0).await {
            Ok(common) => Some(common),
            Err(err) => {
                let ranges = req.0.iter().map(|range| {
                    self.fetch_vid_common_range::<Types>(VidCommonRangeRequest {
                        start: range.start,
                        end: range.end,
                    })
                });
                self.handle_result(route, fall_back(err, ranges).await)
            },
        }
    }
}

/// Serve a ranges request from the per-range endpoints instead.
///
/// A peer that predates the ranges endpoints answers them with a 404 or a 405, and its error body
/// is not always in the envelope this client decodes, so any failure falls back rather than only
/// the ones that can be identified. The ranges request is an optimization over these, so the
/// fallback is exactly the work the caller would otherwise have done.
async fn fall_back<T, F>(
    err: anyhow::Error,
    ranges: impl Iterator<Item = F>,
) -> anyhow::Result<Vec<T>>
where
    F: Future<Output = anyhow::Result<NonEmptyRange<T>>>,
{
    tracing::info!(%err, "peer did not serve ranges request, falling back to per-range fetches");

    // One at a time. The whole set was one request, and fanning it out to a range fetch per
    // height all at once would hit the peer harder than the scanner did before batching.
    let mut objs = vec![];
    for range in ranges {
        objs.extend(range.await?);
    }
    Ok(objs)
}

// The SQL test databases (`TmpDb`) are not built on Windows.
#[cfg(all(test, not(target_os = "windows")))]
mod test {
    use std::{
        any,
        future::IntoFuture,
        marker::PhantomData,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::{Router, extract::Path, http::HeaderMap, response::Response, routing::get};
    use committable::Committable;
    use futures::{future::join, stream::StreamExt};
    use hotshot_example_types::node_types::TEST_VERSIONS;
    use hotshot_types::{
        data::{VidCommon, ViewNumber},
        traits::signature_key::SchemeId,
    };
    use rstest_reuse::apply;
    use tokio::{task::JoinHandle, time::timeout};

    use super::*;
    use crate::{
        availability::{
            AvailabilityDataSource, BlockId, BlockInfo, BlockQueryData, BlockWithTransaction,
            Certificate2, Fetch, LeafId, UpdateAvailabilityData, VidCommonQueryData,
        },
        data_source::{
            AvailabilityProvider, FetchingDataSource, Transaction, VersionedDataSource,
            storage::{
                AvailabilityStorage, UpdateAvailabilityStorage,
                fail_storage::{FailStorage, FailableAction},
                pruning::{PrunedHeightStorage, PrunerCfg, StrippedHeight},
            },
        },
        fetching::{
            Request,
            provider::{
                AnyProvider, NoFetching, Provider as ProviderTrait, TestProvider, test_fixtures,
            },
        },
        node::data_source::NodeDataSource,
        testing::{
            chain::{ChainNode, genesis_vid},
            consensus::{MockDataSource, SavePrunedHeight, TestSqlDb, sql_dbs},
            mocks::{MockPayload, MockTransaction, MockTypes, mock_transaction},
            sleep,
        },
        types::HeightIndexed,
    };

    type Provider = TestProvider<TrustedQueryServiceProvider>;

    fn ignore<T>(_: T) {}

    /// Blocks a peer has decided after genesis: enough for every test in this module.
    const PEER_BLOCKS: usize = 6;

    /// A peer that has already decided a short chain, standing in for a node following consensus.
    async fn peer() -> ChainNode<MockDataSource> {
        let mut peer = ChainNode::new().await;
        peer.push_empty(PEER_BLOCKS).await;
        peer
    }

    /// A peer whose chain decides `tx` in a block in the middle.
    async fn peer_with_transaction(tx: MockTransaction) -> ChainNode<MockDataSource> {
        let mut peer = ChainNode::new().await;
        peer.push_empty(PEER_BLOCKS / 2).await;
        peer.push([tx]).await;
        peer.push_empty(PEER_BLOCKS / 2 - 1).await;
        peer
    }

    async fn v6_leaf(number: u64) -> LeafQueryData<MockTypes> {
        use committable::Committable;
        use hotshot_types::{data::Leaf2, simple_certificate::QuorumCertificate2};

        let mut leaf = Leaf2::<MockTypes>::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test.base,
        )
        .await;
        leaf.block_header_mut().block_number = number;
        let mut qc = QuorumCertificate2::<MockTypes>::genesis(
            &Default::default(),
            &Default::default(),
            TEST_VERSIONS.test,
        )
        .await;
        qc.view_number = ViewNumber::new(number);
        qc.data.leaf_commit = Committable::commit(&leaf);
        LeafQueryData::new(leaf, qc).unwrap()
    }

    /// A cert2 finalizing `leaf`.
    fn cert2_for(leaf: &LeafQueryData<MockTypes>) -> Certificate2<MockTypes> {
        use committable::Committable;
        use hotshot_types::simple_vote::Vote2Data;

        let data = Vote2Data {
            leaf_commit: leaf.leaf().commit(),
            epoch: Default::default(),
            block_number: leaf.height(),
        };
        Certificate2::new(
            data.clone(),
            data.commit(),
            leaf.leaf().view_number(),
            None,
            PhantomData,
        )
    }

    /// Serve the availability API for `data_source` on a fresh port and return the port and the
    /// task running the server.
    async fn serve_availability<D>(data_source: D) -> (u16, JoinHandle<()>)
    where
        D: AvailabilityDataSource<MockTypes> + VersionedDataSource + Send + Sync + 'static,
        for<'a> D::ReadOnly<'a>: AvailabilityStorage<MockTypes>,
    {
        test_fixtures::serve_availability(data_source).await
    }

    fn trusted_provider(port: u16) -> TrustedQueryServiceProvider {
        TrustedQueryServiceProvider::new(format!("http://localhost:{port}").parse().unwrap())
    }

    /// Build a data source suitable for this suite of tests.
    async fn builder<Db: TestSqlDb, P: AvailabilityProvider<MockTypes> + Clone>(
        db: &Db,
        provider: &P,
    ) -> crate::data_source::fetching::Builder<MockTypes, Db::Storage, P> {
        FetchingDataSource::builder(db.storage().await.unwrap(), (*provider).clone())
            // We disable proactive fetching for these tests, since we are intending to test on
            // demand fetching, and proactive fetching could lead to false successes.
            .disable_proactive_fetching()
    }

    /// A data source suitable for this suite of tests, with the default options.
    async fn data_source<Db: TestSqlDb, P: AvailabilityProvider<MockTypes> + Clone>(
        db: &Db,
        provider: &P,
    ) -> FetchingDataSource<MockTypes, Db::Storage, P> {
        builder(db, provider).await.build().await.unwrap()
    }

    /// Store leaves `0..=height`, each with an empty block and VID common, and return them with
    /// the VID common every block shares, for seeding another node with a subset.
    async fn seed_chain<Db: TestSqlDb, P: AvailabilityProvider<MockTypes> + Clone>(
        ds: &FetchingDataSource<MockTypes, Db::Storage, P>,
        height: u64,
    ) -> (Vec<LeafQueryData<MockTypes>>, VidCommon) {
        let mut leaves = Vec::new();
        for n in 0..=height {
            leaves.push(v6_leaf(n).await);
        }
        let (common, _) = genesis_vid(leaves[0].header());
        let mut tx = ds.write().await.unwrap();
        for leaf in &leaves {
            tx.insert_leaf(leaf).await.unwrap();
            let block =
                BlockQueryData::<MockTypes>::new(leaf.header().clone(), MockPayload::genesis());
            tx.insert_block(&block).await.unwrap();
            let vid = VidCommonQueryData::<MockTypes>::new(leaf.header().clone(), common.clone());
            tx.insert_vid(&vid, None).await.unwrap();
        }
        tx.commit().await.unwrap();
        (leaves, common)
    }

    #[apply(sql_dbs)]
    async fn test_fetch_on_request<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = data_source(&db, &provider).await;

        // Wait until the block height reaches 6. This gives us the genesis block, one additional
        // block at the end, and then one block to play around with fetching each type of resource:
        // * Leaf
        // * Block
        // * Payload
        // * VID common
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(5).collect::<Vec<_>>().await;
        let test_leaf = &leaves[0];
        let test_block = &leaves[1];
        let test_payload = &leaves[2];
        let test_common = &leaves[3];

        // Make requests for missing data that should _not_ trigger an active fetch:
        tracing::info!("requesting unfetchable resources");
        let mut fetches = vec![];
        // * An unknown leaf hash.
        fetches.push(data_source.get_leaf(test_leaf.hash()).await.map(ignore));
        // * An unknown leaf height.
        fetches.push(
            data_source
                .get_leaf(test_leaf.height() as usize)
                .await
                .map(ignore),
        );
        // * An unknown block hash.
        fetches.push(
            data_source
                .get_block(test_block.block_hash())
                .await
                .map(ignore),
        );
        fetches.push(
            data_source
                .get_payload(test_payload.block_hash())
                .await
                .map(ignore),
        );
        fetches.push(
            data_source
                .get_vid_common(test_common.block_hash())
                .await
                .map(ignore),
        );
        // * An unknown block height.
        fetches.push(
            data_source
                .get_block(test_block.height() as usize)
                .await
                .map(ignore),
        );
        fetches.push(
            data_source
                .get_payload(test_payload.height() as usize)
                .await
                .map(ignore),
        );
        fetches.push(
            data_source
                .get_vid_common(test_common.height() as usize)
                .await
                .map(ignore),
        );
        // * Genesis VID common (no VID for genesis)
        fetches.push(data_source.get_vid_common(0).await.map(ignore));
        // * An unknown transaction.
        fetches.push(
            data_source
                .get_block_containing_transaction(mock_transaction(vec![]).commit())
                .await
                .map(ignore),
        );

        // Even if we give data extra time to propagate, these requests will not resolve, since we
        // didn't trigger any active fetches.
        sleep(Duration::from_secs(1)).await;
        for (i, fetch) in fetches.into_iter().enumerate() {
            tracing::info!("checking fetch {i} is unresolved");
            fetch.try_resolve().unwrap_err();
        }

        // Now we will actually fetch the missing data. First, since our node is not really
        // connected to consensus, we need to give it a leaf after the range of interest so it
        // learns about the correct block height. We will temporarily lock requests to the provider
        // so that we can verify that without the provider, the node does _not_ get the data.
        provider.block().await;
        data_source
            .append(leaves.last().cloned().unwrap().into())
            .await
            .unwrap();

        tracing::info!("requesting fetchable resources");
        let req_leaf = data_source.get_leaf(test_leaf.height() as usize).await;
        let req_block = data_source.get_block(test_block.height() as usize).await;
        let req_payload = data_source
            .get_payload(test_payload.height() as usize)
            .await;
        let req_common = data_source
            .get_vid_common(test_common.height() as usize)
            .await;

        // Give the requests some extra time to complete, and check that they still haven't
        // resolved, since the provider is blocked. This just ensures the integrity of the test by
        // checking the node didn't mysteriously get the block from somewhere else, so that when we
        // unblock the provider and the node finally gets the block, we know it came from the
        // provider.
        sleep(Duration::from_secs(1)).await;
        req_leaf.try_resolve().unwrap_err();
        req_block.try_resolve().unwrap_err();
        req_payload.try_resolve().unwrap_err();
        req_common.try_resolve().unwrap_err();

        // Unblock the request and see that we eventually receive the data.
        provider.unblock().await;
        let leaf = data_source
            .get_leaf(test_leaf.height() as usize)
            .await
            .await;
        let block = data_source
            .get_block(test_block.height() as usize)
            .await
            .await;
        let payload = data_source
            .get_payload(test_payload.height() as usize)
            .await
            .await;
        let common = data_source
            .get_vid_common(test_common.height() as usize)
            .await
            .await;
        {
            // Verify the data.
            let truth = network.data_source();
            assert_eq!(
                leaf,
                truth.get_leaf(test_leaf.height() as usize).await.await
            );
            assert_eq!(
                block,
                truth.get_block(test_block.height() as usize).await.await
            );
            assert_eq!(
                payload,
                truth
                    .get_payload(test_payload.height() as usize)
                    .await
                    .await
            );
            assert_eq!(
                common,
                truth
                    .get_vid_common(test_common.height() as usize)
                    .await
                    .await
            );
        }

        // Fetching the block and payload should have also fetched the corresponding leaves, since
        // we have an invariant that we should not store a block in the database without its
        // corresponding leaf and header. Thus we should be able to get the leaves even if the
        // provider is blocked.
        provider.block().await;
        for leaf in [test_block, test_payload] {
            tracing::info!("fetching existing leaf {}", leaf.height());
            let fetched_leaf = data_source.get_leaf(leaf.height() as usize).await.await;
            assert_eq!(*leaf, fetched_leaf);
        }

        // On the other hand, fetching the block corresponding to `leaf` _will_ trigger a fetch,
        // since fetching a leaf does not necessarily fetch the corresponding block. We can fetch by
        // hash now, since the presence of the corresponding leaf allows us to confirm that a block
        // with this hash exists, and trigger a fetch for it.
        tracing::info!("fetching block by hash");
        provider.unblock().await;
        {
            let block = data_source.get_block(test_leaf.block_hash()).await.await;
            assert_eq!(block.hash(), leaf.block_hash());
        }

        // Test a similar scenario, but with payload instead of block: we are aware of
        // `leaves.last()` but not the corresponding payload, but we can fetch that payload by block
        // hash.
        tracing::info!("fetching payload by hash");
        {
            let leaf = leaves.last().unwrap();
            let payload = data_source.get_payload(leaf.block_hash()).await.await;
            assert_eq!(payload.height(), leaf.height());
            assert_eq!(payload.block_hash(), leaf.block_hash());
            assert_eq!(payload.hash(), leaf.payload_hash());
        }
    }

    #[apply(sql_dbs)]
    async fn test_fetch_block_and_leaf_concurrently<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = data_source(&db, &provider).await;

        // Wait until the block height reaches 3. This gives us the genesis block, one additional
        // block at the end, and then one block that we can use to test fetching.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(2).collect::<Vec<_>>().await;
        let test_leaf = &leaves[0];

        // Tell the node about a leaf after the one of interest so it learns about the block height.
        data_source.append(leaves[1].clone().into()).await.unwrap();

        // Fetch a leaf and the corresponding block at the same time. This will result in two tasks
        // trying to fetch the same leaf, but one should win and notify the other, which ultimately
        // ends up not fetching anything.
        let (leaf, block) = join(
            data_source
                .get_leaf(test_leaf.height() as usize)
                .await
                .into_future(),
            data_source
                .get_block(test_leaf.height() as usize)
                .await
                .into_future(),
        )
        .await;
        assert_eq!(leaf, *test_leaf);
        assert_eq!(leaf.header(), block.header());
    }

    /// Forwards requests to a peer and records the type of each one.
    #[derive(Clone, Debug)]
    struct Recorder {
        inner: TrustedQueryServiceProvider,
        requests: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl<T> ProviderTrait<MockTypes, T> for Recorder
    where
        T: Request<MockTypes> + 'static,
        TrustedQueryServiceProvider: ProviderTrait<MockTypes, T>,
    {
        async fn fetch(&self, req: T) -> Option<T::Response> {
            self.requests.lock().unwrap().push(any::type_name::<T>());
            self.inner.fetch(req).await
        }
    }

    /// A node that knows the chain height but stores none of the leaves below it.
    struct MissingBlocks<Db: TestSqlDb> {
        network: ChainNode<MockDataSource>,
        _server: JoinHandle<()>,
        _db: Db,
        provider: Recorder,
        data_source: FetchingDataSource<MockTypes, Db::Storage, Recorder>,
        tx_heights: Vec<u64>,
        end: u64,
    }

    impl<Db: TestSqlDb> MissingBlocks<Db> {
        async fn init() -> Self {
            let mut network = ChainNode::<MockDataSource>::new().await;
            // Distinct payloads, so one VID common row cannot cover several heights.
            let mut tx_heights = Vec::new();
            for i in 0..3u8 {
                network.push_empty(1).await;
                let block = network.push([mock_transaction(vec![i; 3])]).await;
                tx_heights.push(block.height());
            }
            network.push_empty(1).await;
            let (port, server) = serve_availability(network.data_source()).await;
            let db = Db::init().await;
            let provider = Recorder {
                inner: trusted_provider(port),
                requests: Default::default(),
            };
            // No aggregator, whose block fetches would mask what each test requests.
            let data_source = builder(&db, &provider)
                .await
                .disable_aggregator()
                .build()
                .await
                .unwrap();

            let end = tx_heights.last().unwrap() + 1;

            let node = Self {
                network,
                _server: server,
                _db: db,
                provider,
                data_source,
                tx_heights,
                end,
            };
            // Learn the block height without `append`, whose parent fetch would walk back the chain.
            node.insert_leaf(end).await;
            node
        }

        async fn insert_leaf(&self, height: u64) {
            let leaf = self
                .network
                .data_source()
                .get_leaf(height as usize)
                .await
                .await;
            let mut tx = self.data_source.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.commit().await.unwrap();
        }

        /// Wait until the VID common of every block in `tx_heights` is stored.
        async fn wait_for_vid_common(&self) {
            // Polls storage, since `get_vid_common` would trigger its own fetch.
            for &h in &self.tx_heights {
                timeout(Duration::from_secs(10), async {
                    loop {
                        let mut tx = self.data_source.read().await.unwrap();
                        let id = BlockId::<MockTypes>::Number(h as usize);
                        if tx.get_vid_common(id).await.is_ok() {
                            break;
                        }
                        drop(tx);
                        sleep(Duration::from_millis(100)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("VID common for block {h} was never fetched"));
            }
        }
    }

    /// Blocks fetched in height order, each with a missing leaf, also get their VID common.
    #[apply(sql_dbs)]
    async fn test_fetch_block_backfills_vid_common<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let node = MissingBlocks::<Db>::init().await;
        for h in 1..node.end {
            node.data_source.get_block(h as usize).await.await;
        }
        node.wait_for_vid_common().await;
    }

    /// Leaves fetched first, as a leaf stream does, then their blocks: the block fetch finds the
    /// header present and must still request VID common.
    #[apply(sql_dbs)]
    async fn test_fetch_block_after_leaf_backfills_vid_common<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let node = MissingBlocks::<Db>::init().await;
        node.data_source
            .get_leaf_range(1..node.end as usize)
            .await
            .then(Fetch::resolve)
            .collect::<Vec<_>>()
            .await;
        for &h in &node.tx_heights {
            node.data_source.get_block(h as usize).await.await;
        }
        node.wait_for_vid_common().await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_block_range_backfills_vid_common<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let node = MissingBlocks::<Db>::init().await;
        node.data_source
            .get_block_range(1..node.end as usize)
            .await
            .then(Fetch::resolve)
            .collect::<Vec<_>>()
            .await;
        node.wait_for_vid_common().await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_leaf_fetches_only_leaf<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let node = MissingBlocks::<Db>::init().await;
        let h = node.tx_heights[0];
        // A stored parent leaves nothing for the parent recovery to fetch.
        node.insert_leaf(h - 1).await;
        node.data_source.get_leaf(h as usize).await.await;
        // Derived fetches would be spawned by the leaf's callbacks, right after it is stored.
        sleep(Duration::from_secs(1)).await;
        let requests = node.provider.requests.lock().unwrap().clone();
        assert!(
            !requests.is_empty()
                && requests.iter().all(|&req| {
                    req == any::type_name::<LeafRequest>()
                        || req == any::type_name::<Certificate2Request>()
                }),
            "{requests:?}"
        );
    }

    #[apply(sql_dbs)]
    async fn test_fetch_different_blocks_same_payload<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = data_source(&db, &provider).await;

        // Wait until the block height reaches 4. This gives us the genesis block, one additional
        // block at the end, and then two blocks that we can use to test fetching.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(4).collect::<Vec<_>>().await;

        // Tell the node about a leaf after the range of interest so it learns about the block
        // height.
        data_source
            .append(leaves.last().cloned().unwrap().into())
            .await
            .unwrap();

        // All the blocks here are empty, so they have the same payload:
        assert_eq!(leaves[0].payload_hash(), leaves[1].payload_hash());
        // If we fetch both blocks at the same time, we can check that we haven't broken anything
        // with whatever optimizations we add to deduplicate payload fetching.
        let (block1, block2) = join(
            data_source
                .get_block(leaves[0].height() as usize)
                .await
                .into_future(),
            data_source
                .get_block(leaves[1].height() as usize)
                .await
                .into_future(),
        )
        .await;
        assert_eq!(block1.header(), leaves[0].header());
        assert_eq!(block2.header(), leaves[1].header());
    }

    #[apply(sql_dbs)]
    async fn test_fetch_stream<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = data_source(&db, &provider).await;

        // Subscribe to objects from the future.
        let blocks = data_source.subscribe_blocks(0).await;
        let leaves = data_source.subscribe_leaves(0).await;
        let common = data_source.subscribe_vid_common(0).await;

        // Wait for a few blocks to be finalized.
        let finalized_leaves = network.data_source().subscribe_leaves(0).await;
        let finalized_leaves = finalized_leaves.take(5).collect::<Vec<_>>().await;

        // Tell the node about a leaf after the range of interest so it learns about the block
        // height.
        data_source
            .append(finalized_leaves.last().cloned().unwrap().into())
            .await
            .unwrap();

        // Check the subscriptions.
        let blocks = blocks.take(5).collect::<Vec<_>>().await;
        let leaves = leaves.take(5).collect::<Vec<_>>().await;
        let common = common.take(5).collect::<Vec<_>>().await;
        for i in 0..5 {
            tracing::info!("checking block {i}");
            assert_eq!(leaves[i], finalized_leaves[i]);
            assert_eq!(blocks[i].header(), finalized_leaves[i].header());
            assert_eq!(common[i], data_source.get_vid_common(i).await.await);
        }
    }

    #[apply(sql_dbs)]
    async fn test_fetch_range_start<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = data_source(&db, &provider).await;

        // Wait for a few blocks to be finalized.
        let finalized_leaves = network.data_source().subscribe_leaves(0).await;
        let finalized_leaves = finalized_leaves.take(5).collect::<Vec<_>>().await;

        // Tell the node about a leaf after the range of interest (so it learns about the block
        // height) and one in the middle of the range, to test what happens when data is missing
        // from the beginning of the range but other data is available.
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(&finalized_leaves[2]).await.unwrap();
        tx.insert_leaf(&finalized_leaves[4]).await.unwrap();
        tx.commit().await.unwrap();

        // Get the whole range of leaves.
        let leaves = data_source
            .get_leaf_range(..5)
            .await
            .then(Fetch::resolve)
            .collect::<Vec<_>>()
            .await;
        for i in 0..5 {
            tracing::info!("checking leaf {i}");
            assert_eq!(leaves[i], finalized_leaves[i]);
        }
    }

    #[apply(sql_dbs)]
    async fn fetch_transaction<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided a block containing the transaction.
        let tx = mock_transaction(vec![1, 2, 3]);
        let network = peer_with_transaction(tx.clone()).await;

        // Start a web server that the non-consensus node can use to fetch blocks. This test
        // fetches passively, so nothing ever contacts the server; it is here only to mirror the
        // other tests' setup.
        let (_port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus. We don't give it a
        // fetcher since transactions are always fetched passively anyways.
        let db = Db::init().await;
        let data_source = data_source(&db, &NoFetching).await;

        // Subscribe to blocks.
        let mut leaves = network.data_source().subscribe_leaves(1).await;
        let mut blocks = network.data_source().subscribe_blocks(1).await;

        // Subscribe to a transaction this data source hasn't seen yet. This is completely passive
        // and works without a fetcher; we don't trigger fetches for transactions that we don't know
        // exist.
        let fut = data_source
            .get_block_containing_transaction(tx.commit())
            .await;

        // Send blocks to the query service, the future will resolve as soon as it sees a block
        // containing the transaction.
        let block = loop {
            let leaf = leaves.next().await.unwrap();
            let block = blocks.next().await.unwrap();

            data_source
                .append(BlockInfo::new(leaf, Some(block.clone()), None, None))
                .await
                .unwrap();

            if block.transaction_by_hash(tx.commit()).is_some() {
                break block;
            }
        };
        tracing::info!("transaction included in block {}", block.height());

        let fetched_tx = fut.await;
        assert_eq!(
            fetched_tx,
            BlockWithTransaction::with_hash(block, tx.commit()).unwrap()
        );

        // Future queries for this transaction resolve immediately.
        assert_eq!(
            fetched_tx,
            data_source
                .get_block_containing_transaction(tx.commit())
                .await
                .await
        );
    }

    #[apply(sql_dbs)]
    async fn test_retry<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = builder(&db, &provider)
            .await
            .with_max_retry_interval(Duration::from_secs(1))
            .build()
            .await
            .unwrap();

        // Wait until the block height reaches 3. This gives us the genesis block, one additional
        // block at the end, and one block to try fetching.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(2).collect::<Vec<_>>().await;
        let test_leaf = &leaves[0];

        // Cause requests to fail temporarily, so we can test retries.
        provider.fail();

        // Give the node a leaf after the range of interest so it learns about the correct block
        // height.
        data_source
            .append(leaves.last().cloned().unwrap().into())
            .await
            .unwrap();

        tracing::info!("requesting leaf from failing providers");
        let fut = data_source.get_leaf(test_leaf.height() as usize).await;

        // Wait a few retries and check that the request has not completed, since the provider is
        // failing.
        sleep(Duration::from_secs(5)).await;
        fut.try_resolve().unwrap_err();

        // As soon as the provider recovers, the request can complete.
        provider.unfail();
        assert_eq!(
            data_source
                .get_leaf(test_leaf.height() as usize)
                .await
                .await,
            *test_leaf
        );
    }

    #[apply(sql_dbs)]
    async fn test_archive_recovery<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer. The
        // data source is at first configured to aggressively prune data.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let storage = db
            .pruning_storage(
                PrunerCfg::new()
                    .with_target_retention(Duration::from_secs(0))
                    .with_interval(Duration::from_secs(5)),
            )
            .await
            .unwrap();
        let mut data_source = FetchingDataSource::builder(storage, provider.clone())
            // Set a fast retry for failed operations. Occasionally storage operations will fail due
            // to conflicting write-mode transactions running concurrently. This is ok as they will
            // be retried. Having a fast retry interval speeds up the test.
            .with_min_retry_interval(Duration::from_millis(100))
            // Randomize retries a lot. This will temporarlly separate competing transactions write
            // transactions with high probability, so that one of them quickly gets exclusive access
            // to the database.
            .with_retry_jitter()
            .build()
            .await
            .unwrap();

        // Wait until a few blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(5).collect::<Vec<_>>().await;

        // The disconnected data source has no data yet, so it hasn't done any pruning.
        let pruned_height = data_source
            .read()
            .await
            .unwrap()
            .load_pruned_height()
            .await
            .unwrap();
        // Either None or 0 is acceptable, depending on whether or not the prover has run yet.
        assert!(matches!(pruned_height, None | Some(0)), "{pruned_height:?}");

        // Send the first leaf, so the database is no longer fresh and keeps the blocks below the
        // next one. Then send the last leaf so it learns about the height and fetches the missing
        // data.
        data_source.append(leaves[0].clone().into()).await.unwrap();
        let last_leaf = leaves.last().unwrap();
        data_source.append(last_leaf.clone().into()).await.unwrap();

        // Trigger a fetch of each leaf so the database gets populated.
        for i in 1..=last_leaf.height() {
            tracing::info!(i, "fetching leaf");
            assert_eq!(
                data_source.get_leaf(i as usize).await.await,
                leaves[i as usize - 1]
            );
        }

        // After a bit of time, the pruner has run and deleted all the missing data we just fetched.
        loop {
            let pruned_height = data_source
                .read()
                .await
                .unwrap()
                .load_pruned_height()
                .await
                .unwrap();
            if pruned_height == Some(last_leaf.height()) {
                break;
            }
            tracing::info!(
                ?pruned_height,
                target_height = last_leaf.height(),
                "waiting for pruner to run"
            );
            sleep(Duration::from_secs(1)).await;
        }

        // Now close the data source and restart it with archive recovery.
        data_source =
            FetchingDataSource::builder(db.archive_storage().await.unwrap(), provider.clone())
                .with_proactive_interval(Duration::from_secs(1))
                .with_sync_status_ttl(Duration::from_secs(1))
                .build()
                .await
                .unwrap();

        // Pruned height should be reset.
        let pruned_height = data_source
            .read()
            .await
            .unwrap()
            .load_pruned_height()
            .await
            .unwrap();
        assert_eq!(pruned_height, None);

        // The node has pruned all of it's data including the latest block, so it's forgotten the
        // block height. We need to give it another leaf with some height so it will be willing to
        // fetch.
        data_source.append(last_leaf.clone().into()).await.unwrap();

        // Wait for the data to be restored. It should be restored by the next major scan.
        loop {
            let sync_status = data_source.sync_status().await.unwrap();
            if sync_status.is_fully_synced() {
                break;
            }
            tracing::info!(?sync_status, "waiting for node to sync");
            sleep(Duration::from_secs(1)).await;
        }

        // The node remains fully synced even after some time; no pruning.
        sleep(Duration::from_secs(3)).await;
        let sync_status = data_source.sync_status().await.unwrap();
        assert!(sync_status.is_fully_synced(), "{sync_status:#?}");
    }

    #[derive(Clone, Copy, Debug)]
    enum FailureType {
        Begin,
        Write,
        Commit,
    }

    async fn test_fetch_storage_failure_helper<Db: TestSqlDb>(failure: FailureType) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_max_retry_interval(Duration::from_millis(100))
            .with_retry_timeout(Duration::from_secs(1))
            .build()
            .await
            .unwrap();

        // Wait until a couple of blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(2).collect::<Vec<_>>().await;

        // Send the last leaf to the disconnected data source so it learns about the height.
        let last_leaf = leaves.last().unwrap();
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(last_leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Trigger a fetch of the first leaf; it should resolve even if we fail to store the leaf.
        tracing::info!("fetch with write failure");
        match failure {
            FailureType::Begin => {
                data_source
                    .as_ref()
                    .fail_begins_writable(FailableAction::Any)
                    .await
            },
            FailureType::Write => data_source.as_ref().fail_writes(FailableAction::Any).await,
            FailureType::Commit => data_source.as_ref().fail_commits(FailableAction::Any).await,
        }
        assert_eq!(leaves[0], data_source.get_leaf(1).await.await);
        data_source.as_ref().pass().await;

        // It is possible that the fetch above completes, notifies the subscriber,
        // and the fetch below quickly subscribes and gets notified by the same loop.
        // We add a delay here to avoid this situation.
        // This is not a bug, as being notified after subscribing is fine.
        sleep(Duration::from_secs(1)).await;

        // We can get the same leaf again, this will again trigger an active fetch since storage
        // failed the first time.
        tracing::info!("fetch with write success");
        let fetch = data_source.get_leaf(1).await;
        assert!(fetch.is_pending());
        assert_eq!(leaves[0], fetch.await);

        sleep(Duration::from_secs(1)).await;

        // Finally, we should have the leaf locally and not need to fetch it.
        tracing::info!("retrieve from storage");
        let fetch = data_source.get_leaf(1).await;
        assert_eq!(leaves[0], fetch.try_resolve().ok().unwrap());
    }

    /// Consensus storage deletes its copy of a decided leaf and its cert2 once they are appended, so
    /// `append` must not report success for what it did not store.
    #[apply(sql_dbs)]
    async fn test_append_fails_unless_leaf_and_cert2_are_stored<Db: TestSqlDb>(
        _db: PhantomData<Db>,
    ) {
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, NoFetching)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(10))
            .with_max_retry_interval(Duration::from_millis(100))
            .with_retry_timeout(Duration::from_millis(500))
            .build()
            .await
            .unwrap();
        let leaf = v6_leaf(1).await;
        let cert2 = cert2_for(&leaf);
        let info = || BlockInfo::from(leaf.clone()).with_cert2(cert2.clone());

        data_source.as_ref().fail_commits(FailableAction::Any).await;
        data_source.append(info()).await.unwrap_err();
        data_source.as_ref().pass().await;
        {
            let mut tx = data_source.read().await.unwrap();
            assert_eq!(tx.load_cert2(1).await.unwrap(), None);
        }

        // Consensus storage still has them and sends them again.
        data_source.append(info()).await.unwrap();
        let mut tx = data_source.read().await.unwrap();
        assert_eq!(tx.get_leaf(1.into()).await.unwrap(), leaf);
        assert_eq!(tx.load_cert2(1).await.unwrap(), Some(cert2));
    }

    #[apply(sql_dbs)]
    async fn test_fetch_storage_failure_on_begin<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_fetch_storage_failure_helper::<Db>(FailureType::Begin).await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_storage_failure_on_write<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_fetch_storage_failure_helper::<Db>(FailureType::Write).await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_storage_failure_on_commit<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_fetch_storage_failure_helper::<Db>(FailureType::Commit).await;
    }

    async fn test_fetch_storage_failure_retry_helper<Db: TestSqlDb>(failure: FailureType) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .build()
            .await
            .unwrap();

        // Wait until a couple of blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(2).collect::<Vec<_>>().await;

        // Send the last leaf to the disconnected data source so it learns about the height.
        let last_leaf = leaves.last().unwrap();
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(last_leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Trigger a fetch of the first leaf; it should retry until it successfully stores the leaf.
        tracing::info!("fetch with write failure");
        match failure {
            FailureType::Begin => {
                data_source
                    .as_ref()
                    .fail_one_begin_writable(FailableAction::Any)
                    .await
            },
            FailureType::Write => {
                data_source
                    .as_ref()
                    .fail_one_write(FailableAction::Any)
                    .await
            },
            FailureType::Commit => {
                data_source
                    .as_ref()
                    .fail_one_commit(FailableAction::Any)
                    .await
            },
        }
        assert_eq!(leaves[0], data_source.get_leaf(1).await.await);

        // Check that the leaf ended up in local storage.
        let mut tx = data_source.read().await.unwrap();
        assert_eq!(leaves[0], tx.get_leaf(1.into()).await.unwrap());
    }

    #[apply(sql_dbs)]
    async fn test_fetch_storage_failure_retry_on_begin<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_fetch_storage_failure_retry_helper::<Db>(FailureType::Begin).await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_storage_failure_retry_on_write<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_fetch_storage_failure_retry_helper::<Db>(FailureType::Write).await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_storage_failure_retry_on_commit<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_fetch_storage_failure_retry_helper::<Db>(FailureType::Commit).await;
    }

    #[apply(sql_dbs)]
    async fn test_fetch_on_decide<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus.
        let db = Db::init().await;
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let data_source = builder(&db, &provider)
            .await
            .with_max_retry_interval(Duration::from_secs(1))
            .build()
            .await
            .unwrap();

        // Wait until a block has been decided.
        let leaf = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .next()
            .await
            .unwrap();

        // Give the node a decide containing the leaf but no additional information.
        tracing::info!("send decide event");
        data_source.append(leaf.clone().into()).await.unwrap();

        // We will eventually retrieve the corresponding block and VID common, triggered by seeing
        // the leaf.
        tracing::info!("wait");
        sleep(Duration::from_secs(5)).await;

        // Read the missing data directly from storage (via a database transaction), rather than
        // going through the data source, so that this request itself does not trigger a fetch.
        // Thus, this will only work if the data was already fetched, triggered by the leaf.
        let mut tx = data_source.read().await.unwrap();
        let id = BlockId::<MockTypes>::from(leaf.height() as usize);
        let block = tx.get_block(id).await.unwrap();
        let vid = tx.get_vid_common(id).await.unwrap();

        assert_eq!(block.hash(), leaf.block_hash());
        assert_eq!(vid.block_hash(), leaf.block_hash());
    }

    /// A leaf whose parent is at the pruned height does not fetch that parent: the pruner would only
    /// delete it again. Parents above the pruned height are still fetched.
    #[apply(sql_dbs)]
    async fn test_no_parent_fetch_at_pruned_height<Db: TestSqlDb>(_db: PhantomData<Db>)
    where
        for<'a> <Db::Storage as VersionedDataSource>::Transaction<'a>: SavePrunedHeight,
    {
        let network = peer().await;
        let (port, _server) = serve_availability(network.data_source()).await;
        let db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let data_source = builder(&db, &provider)
            .await
            .disable_proactive_fetching()
            .build()
            .await
            .unwrap();

        let leaves = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .take(4)
            .collect::<Vec<_>>()
            .await;
        let pruned = 2;
        {
            let mut tx = data_source.write().await.unwrap();
            tx.save_pruned_height(pruned).await.unwrap();
            tx.commit().await.unwrap();
        }

        // Leaf 4 fetches its missing parent, leaf 3, whose parent is at the pruned height.
        data_source.append(leaves[3].clone().into()).await.unwrap();
        while data_source
            .read()
            .await
            .unwrap()
            .get_leaf(LeafId::<MockTypes>::from(3))
            .await
            .is_err()
        {
            sleep(Duration::from_millis(100)).await;
        }
        // Storage would drop a pruned leaf, so check the requests instead.
        sleep(Duration::from_secs(2)).await;
        let requests = provider.requests();
        let requested = |height| requests.contains(&format!("{:?}", LeafRequest::new(height)));
        assert!(requested(3), "{requests:?}");
        assert!(
            !requested(pruned),
            "the leaf at the pruned height {pruned} was fetched: {requests:?}"
        );
    }

    /// A fresh pruned node starts at its first block above genesis: it marks the blocks below as
    /// pruned before it stores that block, so neither the proactive scan nor the fetches of missing
    /// parents download history the pruner would only delete. A pruned node whose first block is
    /// at height 1 has nothing to skip, and neither has a node that does not prune.
    #[apply(sql_dbs)]
    async fn test_fresh_pruned_start<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let network = peer().await;
        let (port, _server) = serve_availability(network.data_source()).await;
        let leaves = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .take(4)
            .collect::<Vec<_>>()
            .await;

        for (prune, first, pruned) in [(true, 4, Some(3)), (true, 1, None), (false, 4, None)] {
            let db = Db::init().await;
            let provider = Provider::new(trusted_provider(port));
            let storage = if prune {
                // The pruner itself never runs within the test.
                db.pruning_storage(PrunerCfg::new().with_interval(Duration::from_secs(3600)))
                    .await
            } else {
                db.storage().await
            };
            let data_source = FetchingDataSource::builder(storage.unwrap(), provider.clone())
                .with_proactive_interval(Duration::from_secs(1))
                .with_sync_status_ttl(Duration::from_secs(1))
                .build()
                .await
                .unwrap();

            // Only the first block above genesis decides where the node starts.
            data_source
                .append(leaves[first - 1].clone().into())
                .await
                .unwrap();
            data_source.append(leaves[3].clone().into()).await.unwrap();
            let pruned_height = data_source
                .read()
                .await
                .unwrap()
                .load_pruned_height()
                .await
                .unwrap();
            assert_eq!(pruned_height, pruned, "prune {prune}, first block {first}");

            // Long enough for a parent fetch and a proactive scan. Storage would drop a pruned
            // leaf, so check the requests instead.
            if pruned.is_some() {
                sleep(Duration::from_secs(3)).await;
                let requests = provider.requests();
                assert!(
                    requests.iter().all(|req| !req.starts_with("Leaf")),
                    "a fresh pruned node fetched leaves below its first block: {requests:?}"
                );
            }
        }
    }

    /// A pruned node whose first pruner run deleted the genesis block before its first decide, and
    /// that then restarted, is still a fresh pruned node: a data pruned height of 0 with no block
    /// above genesis has pruned nothing above genesis. It starts at its first block above genesis,
    /// as a brand-new database does, so it fetches no leaf below that block.
    #[apply(sql_dbs)]
    async fn test_fresh_pruned_start_at_pruned_height_zero<Db: TestSqlDb>(_db: PhantomData<Db>)
    where
        for<'a> <Db::Storage as VersionedDataSource>::Transaction<'a>: SavePrunedHeight,
    {
        let network = peer().await;
        let (port, _server) = serve_availability(network.data_source()).await;
        let leaves = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .take(4)
            .collect::<Vec<_>>()
            .await;

        let db = Db::init().await;
        let storage = idle_pruning_storage(&db).await;
        {
            let mut tx = storage.write().await.unwrap();
            tx.save_pruned_height(0).await.unwrap();
            tx.commit().await.unwrap();
        }
        let provider = Provider::new(trusted_provider(port));
        let data_source = FetchingDataSource::builder(storage, provider.clone())
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .build()
            .await
            .unwrap();

        let first = &leaves[3];
        data_source.append(first.clone().into()).await.unwrap();
        assert_eq!(
            stored_pruned_height(&data_source).await,
            Some(first.height() - 1)
        );

        // Long enough for a parent fetch and a proactive scan. Storage would drop a pruned leaf, so
        // check the requests instead.
        sleep(Duration::from_secs(3)).await;
        let requests = provider.requests();
        assert!(
            requests.iter().all(|req| !req.starts_with("Leaf")),
            "a fresh pruned node fetched leaves below its first block: {requests:?}"
        );
    }

    /// Only the first block above genesis decides where a fresh pruned node starts: a later block
    /// leaves the data pruned height as the first block set it.
    #[apply(sql_dbs)]
    async fn test_fresh_pruned_start_only_first_block<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let network = peer().await;
        let leaves = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .take(4)
            .collect::<Vec<_>>()
            .await;
        let db = Db::init().await;
        let data_source = FetchingDataSource::builder(idle_pruning_storage(&db).await, NoFetching)
            .disable_proactive_fetching()
            .build()
            .await
            .unwrap();

        let (first, later) = (&leaves[1], &leaves[3]);
        data_source.append(first.clone().into()).await.unwrap();
        assert_eq!(
            stored_pruned_height(&data_source).await,
            Some(first.height() - 1)
        );
        data_source.append(later.clone().into()).await.unwrap();
        assert_eq!(
            stored_pruned_height(&data_source).await,
            Some(first.height() - 1)
        );
    }

    /// A genesis block does not decide where a fresh pruned node starts: the first block above
    /// genesis, appended after it, still marks the blocks below it as pruned.
    #[apply(sql_dbs)]
    async fn test_fresh_pruned_start_after_genesis<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let network = peer().await;
        let leaves = network
            .data_source()
            .subscribe_leaves(0)
            .await
            .take(5)
            .collect::<Vec<_>>()
            .await;
        let db = Db::init().await;
        let data_source = FetchingDataSource::builder(idle_pruning_storage(&db).await, NoFetching)
            .disable_proactive_fetching()
            .build()
            .await
            .unwrap();

        let (genesis, first) = (&leaves[0], &leaves[4]);
        data_source.append(genesis.clone().into()).await.unwrap();
        assert_eq!(stored_pruned_height(&data_source).await, None);
        data_source.append(first.clone().into()).await.unwrap();
        assert_eq!(
            stored_pruned_height(&data_source).await,
            Some(first.height() - 1)
        );
    }

    /// A pruned node that already holds blocks above genesis when it starts is not fresh, for
    /// example a node that ran without pruning and then turns it on: its next block marks nothing
    /// as pruned.
    #[apply(sql_dbs)]
    async fn test_no_fresh_pruned_start_with_blocks<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let network = peer().await;
        let leaves = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .take(4)
            .collect::<Vec<_>>()
            .await;
        let db = Db::init().await;
        {
            // A first run, which neither prunes nor fetches, stores the first blocks.
            let data_source = data_source(&db, &NoFetching).await;
            for leaf in &leaves[..2] {
                data_source.append(leaf.clone().into()).await.unwrap();
            }
        }
        let data_source = FetchingDataSource::builder(idle_pruning_storage(&db).await, NoFetching)
            .disable_proactive_fetching()
            .build()
            .await
            .unwrap();

        data_source.append(leaves[3].clone().into()).await.unwrap();
        assert_eq!(stored_pruned_height(&data_source).await, None);
    }

    /// A pruned node whose data pruned height is above 0 is not fresh, even when it holds no block:
    /// it has pruned blocks above genesis before. Its next block leaves the pruned height as it is.
    #[apply(sql_dbs)]
    async fn test_no_fresh_pruned_start_after_pruning<Db: TestSqlDb>(_db: PhantomData<Db>)
    where
        for<'a> <Db::Storage as VersionedDataSource>::Transaction<'a>: SavePrunedHeight,
    {
        let network = peer().await;
        let leaves = network
            .data_source()
            .subscribe_leaves(1)
            .await
            .take(4)
            .collect::<Vec<_>>()
            .await;
        let db = Db::init().await;
        let storage = idle_pruning_storage(&db).await;
        let pruned = 2;
        {
            let mut tx = storage.write().await.unwrap();
            tx.save_pruned_height(pruned).await.unwrap();
            tx.commit().await.unwrap();
        }
        let data_source = FetchingDataSource::builder(storage, NoFetching)
            .disable_proactive_fetching()
            .build()
            .await
            .unwrap();

        data_source.append(leaves[3].clone().into()).await.unwrap();
        assert_eq!(stored_pruned_height(&data_source).await, Some(pruned));
    }

    /// Pruning storage on `db` whose pruner never runs within a test.
    async fn idle_pruning_storage<Db: TestSqlDb>(db: &Db) -> Db::Storage {
        db.pruning_storage(PrunerCfg::new().with_interval(Duration::from_secs(3600)))
            .await
            .unwrap()
    }

    /// The data pruned height stored under `data_source`.
    async fn stored_pruned_height<D>(data_source: &D) -> Option<u64>
    where
        D: VersionedDataSource,
        for<'a> D::ReadOnly<'a>: PrunedHeightStorage,
    {
        data_source
            .read()
            .await
            .unwrap()
            .load_pruned_height()
            .await
            .unwrap()
    }

    /// A node that fetches a leaf and a cert2 from a peer stores their signatures too.
    #[apply(sql_dbs)]
    async fn test_fetched_certificates_keep_their_signatures<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let mut peer = ChainNode::<MockDataSource>::signed(SchemeId::SlhDsa).await;
        peer.push_empty(PEER_BLOCKS).await;
        let (port, _server) = serve_availability(peer.data_source()).await;

        let db = Db::init().await;
        let node = data_source(&db, &trusted_provider(port)).await;
        // Learn the block height without `append`, which would fetch the parents too.
        let mut tx = node.write().await.unwrap();
        tx.insert_leaf(&peer.chain().tip().leaf).await.unwrap();
        tx.commit().await.unwrap();

        let block = &peer.chain().blocks()[3];
        node.get_leaf(3).await.await;
        node.get_cert2(3).await.await;

        let mut tx = node.read().await.unwrap();
        let leaf = tx.get_leaf(LeafId::Number(3)).await.unwrap();
        assert_eq!(leaf.leaf(), block.leaf.leaf());
        let cert2 = tx.load_cert2(3).await.unwrap();
        assert_eq!(cert2, peer.chain().cert2(block));
    }

    /// A node that backfills from the range endpoints gets the digest form. It stores the leaves
    /// under their hashes, and serves them without the signatures it never had.
    #[apply(sql_dbs)]
    async fn test_backfilled_ranges_are_in_digest_form<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let mut peer = ChainNode::<MockDataSource>::signed(SchemeId::SlhDsa).await;
        peer.push_empty(PEER_BLOCKS).await;
        let (port, _server) = serve_availability(peer.data_source()).await;
        let provider = trusted_provider(port);
        let expected = peer.chain().blocks()[1..5]
            .iter()
            .map(|block| block.leaf.clone().into_digest_form())
            .collect::<Vec<_>>();

        let range = LeafRangeRequest { start: 1, end: 5 };
        let leaves = provider.fetch(range).await.unwrap();
        assert_eq!(leaves, expected);
        let ranges = LeafRangesRequest(vec![1..3, 3..5]);
        let fetched: Vec<LeafQueryData<MockTypes>> = provider.fetch(ranges).await.unwrap();
        assert_eq!(fetched, expected);

        let db = Db::init().await;
        let node = data_source(&db, &provider).await;
        let mut tx = node.write().await.unwrap();
        tx.insert_leaf_range(&leaves).await.unwrap();
        tx.commit().await.unwrap();
        for leaf in expected {
            assert_eq!(node.get_leaf(leaf.hash()).await.await, leaf);
        }
    }

    /// A node does not ask peers for a cert2 it has stripped, neither for a request nor to backfill
    /// a leaf. It asks for the cert2 of the last block of an epoch, and for those further up.
    #[apply(sql_dbs)]
    async fn test_stripped_cert2s_are_not_fetched<Db: TestSqlDb>(_db: PhantomData<Db>)
    where
        for<'a> <Db::Storage as VersionedDataSource>::Transaction<'a>: SavePrunedHeight,
    {
        let stripped = StrippedHeight {
            first_height: 1,
            height: 4,
            epoch_height: 2,
        };
        let (_db, peer, provider, node) = stripped_node::<Db>(SchemeId::SlhDsa, stripped).await;
        for height in 1..=5 {
            node.get_leaf(height).await.await;
        }
        let blocks = peer.chain().blocks();

        let kept = [2, 4, 5];
        for height in kept {
            let cert2 = node.get_cert2(height).await.await;
            assert_eq!(Some(cert2), peer.chain().cert2(&blocks[height as usize]));
        }
        for height in [1, 3] {
            let fetch = node.get_cert2(height).await;
            let cert2 = fetch.with_timeout(Duration::from_secs(1)).await;
            assert_eq!(cert2, None);
            let leaf = node.get_leaf(height as usize).await.await;
            assert_eq!(
                leaf,
                blocks[height as usize].leaf.clone().into_digest_form()
            );
        }
        let requests = provider.requests();
        let requested = |height: &u64| {
            let request = Certificate2Request { height: *height };
            requests.contains(&format!("{request:?}"))
        };
        assert_eq!((1..=5).filter(requested).collect::<Vec<_>>(), kept);
    }

    /// Cert2s with BLS signatures are never stripped, so a node that has stripped the epochs after
    /// them still fetches them, for a request and to backfill a leaf.
    #[apply(sql_dbs)]
    async fn test_bls_cert2s_are_fetched_below_the_stripped_height<Db: TestSqlDb>(
        _db: PhantomData<Db>,
    ) where
        for<'a> <Db::Storage as VersionedDataSource>::Transaction<'a>: SavePrunedHeight,
    {
        let stripped = StrippedHeight {
            first_height: 5,
            height: 6,
            epoch_height: 2,
        };
        let (_db, peer, _, node) = stripped_node::<Db>(SchemeId::Bls, stripped).await;
        let blocks = peer.chain().blocks();
        let fetch = node.get_cert2(1).await;
        let cert2 = fetch.with_timeout(Duration::from_secs(30)).await;
        assert_eq!(cert2, peer.chain().cert2(&blocks[1]));

        for block in &blocks[2..=4] {
            let height = block.height();
            node.get_leaf(height as usize).await.await;
            // Read from storage, as a request would start this fetch by itself.
            let cert2 = timeout(Duration::from_secs(30), async {
                loop {
                    let mut tx = node.read().await.unwrap();
                    if let Some(cert2) = tx.load_cert2(height).await.unwrap() {
                        break cert2;
                    }
                    drop(tx);
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("cert2 {height} was not backfilled"));
            assert_eq!(Some(cert2), peer.chain().cert2(block));
        }
    }

    /// A node that has only the newest leaf and is `stripped`, with its database, the peer it
    /// fetches from, and its provider.
    async fn stripped_node<Db: TestSqlDb>(
        scheme: SchemeId,
        stripped: StrippedHeight,
    ) -> (
        Db,
        ChainNode<MockDataSource>,
        Provider,
        FetchingDataSource<MockTypes, Db::Storage, Provider>,
    )
    where
        for<'a> <Db::Storage as VersionedDataSource>::Transaction<'a>: SavePrunedHeight,
    {
        let mut peer = ChainNode::<MockDataSource>::signed(scheme).await;
        peer.push_empty(PEER_BLOCKS).await;
        let (port, _) = serve_availability(peer.data_source()).await;
        let provider = Provider::new(trusted_provider(port));

        let db = Db::init().await;
        let node = data_source(&db, &provider).await;
        let mut tx = node.write().await.unwrap();
        tx.insert_leaf(&peer.chain().tip().leaf).await.unwrap();
        tx.save_stripped_height(stripped).await.unwrap();
        tx.commit().await.unwrap();
        (db, peer, provider, node)
    }

    /// Test that fetching a leaf also backfills the leaf's cert2.
    ///
    /// A server node stores three V6 leaves and a cert2 for the first one. A client node fetches
    /// the first leaf from the server and must automatically backfill its cert2, without an
    /// explicit cert2 request. Fetching the second leaf, which has no cert2 (the common case,
    /// since only the newest leaf of each decide batch carries one), must resolve as "absent"
    /// and store nothing, rather than retrying forever.
    #[apply(sql_dbs)]
    async fn test_backfill_cert2_with_leaf<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // A server that has V6 leaves and, at height 1, a cert2 in storage.
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        // The leaf at `height` is a decide head and carries a cert2. The leaf at `sparse_height`
        // has none, the common case, since only the newest leaf of each decide batch carries one.
        // The last leaf just seeds the client's block height.
        let height = 1u64;
        let leaf = v6_leaf(height).await;
        let sparse_height = 2u64;
        let sparse_leaf = v6_leaf(sparse_height).await;
        let later_leaf = v6_leaf(3).await;
        let cert2 = cert2_for(&leaf);

        {
            let mut tx = server.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.insert_leaf(&sparse_leaf).await.unwrap();
            tx.insert_leaf(&later_leaf).await.unwrap();
            tx.insert_cert2(height, cert2.clone()).await.unwrap();
            tx.commit().await.unwrap();
        }

        let (port, _server_task) = serve_availability(server).await;

        // A client with no cert2, fetching leaves from the server.
        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = builder(&client_db, &provider)
            .await
            .with_max_retry_interval(Duration::from_secs(1))
            .build()
            .await
            .unwrap();

        // Seed the client with the later leaf so it knows the block height and can actively fetch
        // the earlier leaf. This carries no cert2, so it does not pre-populate what we are testing.
        {
            let mut tx = client.write().await.unwrap();
            tx.insert_leaf(&later_leaf).await.unwrap();
            tx.commit().await.unwrap();
        }

        // Fetching the earlier leaf triggers the cert2 backfill callback.
        let fetched = client
            .get_leaf(height as usize)
            .await
            .with_timeout(Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(fetched.height(), height);

        // The cert2 is backfilled into the client's storage without an explicit cert2 request.
        // Read it directly from storage so this check does not itself trigger a fetch.
        let backfilled = timeout(Duration::from_secs(30), async {
            loop {
                {
                    let mut tx = client.read().await.unwrap();
                    if let Some(cert2) = tx.load_cert2(height).await.unwrap() {
                        break cert2;
                    }
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("cert2 was not backfilled");
        assert_eq!(backfilled.data.leaf_commit, cert2.data.leaf_commit);

        // Fetching a leaf with no cert2 (the sparse common case) resolves the backfill as
        // "absent": the fetch completes and nothing is stored, rather than retrying forever.
        let fetched = client
            .get_leaf(sparse_height as usize)
            .await
            .with_timeout(Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(fetched.height(), sparse_height);
        sleep(Duration::from_secs(1)).await;
        {
            let mut tx = client.read().await.unwrap();
            let cert2: Option<Certificate2<MockTypes>> =
                tx.load_cert2(sparse_height).await.unwrap();
            assert!(cert2.is_none());
        }
    }

    #[apply(sql_dbs)]
    async fn test_backfill_cert2_with_scanner<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // A server holding full blocks (so the scanner's block fetch succeeds) and, at height 1, a
        // cert2. The scanner fetches missing blocks, which triggers the leaf fetch and hence the
        // cert2 backfill.
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        // The scanner scans the whole range `[0, block_height)`, so the server needs a contiguous
        // set of leaves and blocks from genesis. Only height 1 carries a cert2.
        let height = 1u64;
        let mut leaves = Vec::new();
        for n in 0..=2 {
            leaves.push(v6_leaf(n).await);
        }
        let leaf = leaves[height as usize].clone();
        let tip = leaves.last().unwrap().clone();
        let cert2 = cert2_for(&leaf);
        {
            let mut tx = server.write().await.unwrap();
            for l in &leaves {
                tx.insert_leaf(l).await.unwrap();
                let block =
                    BlockQueryData::<MockTypes>::new(l.header().clone(), MockPayload::genesis());
                tx.insert_block(&block).await.unwrap();
            }
            tx.insert_cert2(height, cert2.clone()).await.unwrap();
            tx.commit().await.unwrap();
        }

        let (port, _server_task) = serve_availability(server).await;

        // A client that fetches from the server and runs the proactive scanner frequently. We do
        // NOT call get_leaf/get_cert2 ourselves: the scanner alone should discover the missing
        // history and backfill the cert2 as a side effect of fetching the leaf.
        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = FetchingDataSource::builder(client_db.storage().await.unwrap(), provider)
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .with_max_retry_interval(Duration::from_secs(1))
            .build()
            .await
            .unwrap();

        // Seed the tip so the scanner knows the block height and scans the range below it.
        {
            let mut tx = client.write().await.unwrap();
            tx.insert_leaf(&tip).await.unwrap();
            let tip_block =
                BlockQueryData::<MockTypes>::new(tip.header().clone(), MockPayload::genesis());
            tx.insert_block(&tip_block).await.unwrap();
            tx.commit().await.unwrap();
        }

        let backfilled = timeout(Duration::from_secs(30), async {
            loop {
                {
                    let mut tx = client.read().await.unwrap();
                    if let Some(cert2) = tx.load_cert2(height).await.unwrap() {
                        break cert2;
                    }
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("scanner did not backfill cert2");
        assert_eq!(backfilled.data.leaf_commit, cert2.data.leaf_commit);
    }

    /// A cert2 from consensus must wake anyone already waiting on it; only the peer-fetch path
    /// used to notify, so a `get_cert2` issued before the decide stayed pending forever.
    #[apply(sql_dbs)]
    async fn test_append_notifies_cert2_waiters<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let db = Db::init().await;
        let ds = data_source(&db, &NoFetching).await;

        // Height 1 is unknown, so the request waits purely on a notification, as a client
        // asking ahead of the decide does.
        {
            let mut tx = ds.write().await.unwrap();
            tx.insert_leaf(&v6_leaf(0).await).await.unwrap();
            tx.commit().await.unwrap();
        }

        let leaf = v6_leaf(1).await;
        let cert2 = cert2_for(&leaf);
        let fetch = ds.get_cert2(leaf.height()).await;

        ds.append(BlockInfo::from(leaf).with_cert2(cert2.clone()))
            .await
            .unwrap();

        let fetched = timeout(Duration::from_secs(30), fetch.into_future())
            .await
            .expect("append did not notify cert2 waiters");
        assert_eq!(fetched.data.leaf_commit, cert2.data.leaf_commit);
    }

    /// `append` fetches a decided leaf's missing block and VID common and drops the handles. A
    /// handle is only a notifier subscription; the fetch is detached and must still finish.
    #[apply(sql_dbs)]
    async fn test_append_fetches_missing_objects_after_dropping_handles<Db: TestSqlDb>(
        _db: PhantomData<Db>,
    ) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;
        let (leaves, _common) = seed_chain::<Db, _>(&server, 1).await;
        let (port, _server_task) = serve_availability(server).await;

        // Proactive fetching and the aggregator are off, so only `append` can fetch these.
        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = builder(&client_db, &provider)
            .await
            .disable_aggregator()
            .build()
            .await
            .unwrap();

        client
            .append(BlockInfo::new(leaves[1].clone(), None, None, None))
            .await
            .unwrap();

        // Read straight from storage, so the check cannot itself trigger the fetch it is verifying.
        let id = BlockId::<MockTypes>::Number(leaves[1].height() as usize);
        timeout(Duration::from_secs(30), async {
            loop {
                {
                    let mut tx = client.read().await.unwrap();
                    if tx.get_block(id).await.is_ok() && tx.get_vid_common(id).await.is_ok() {
                        break;
                    }
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("dropping the fetch handles stopped the fetches");
    }

    /// Consensus attaches a cert2 only to the newest leaf of a decide batch, and `append` is not
    /// a fetch, so an older leaf's cert2 has to be asked for there.
    #[apply(sql_dbs)]
    async fn test_backfill_cert2_for_appended_leaf<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let leaves = [v6_leaf(0).await, v6_leaf(1).await, v6_leaf(2).await];
        let cert2 = cert2_for(&leaves[1]);

        // The server holds only the cert2, so nothing but a cert2 request can deliver it.
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;
        {
            let mut tx = server.write().await.unwrap();
            tx.insert_cert2(leaves[1].height(), cert2.clone())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let (port, _server_task) = serve_availability(server).await;

        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = builder(&client_db, &provider)
            .await
            .with_max_retry_interval(Duration::from_secs(1))
            .disable_aggregator()
            .build()
            .await
            .unwrap();
        {
            let mut tx = client.write().await.unwrap();
            tx.insert_leaf(&leaves[0]).await.unwrap();
            tx.commit().await.unwrap();
        }

        // A decide batch: the older leaf without a cert2, the newest with its own.
        let (common, _) = genesis_vid(leaves[1].header());
        let block_info = |leaf: &LeafQueryData<MockTypes>| {
            let header = leaf.header().clone();
            BlockInfo::new(
                leaf.clone(),
                Some(BlockQueryData::<MockTypes>::new(
                    header.clone(),
                    MockPayload::genesis(),
                )),
                Some(VidCommonQueryData::<MockTypes>::new(header, common.clone())),
                None,
            )
        };
        client.append(block_info(&leaves[1])).await.unwrap();
        client
            .append(block_info(&leaves[2]).with_cert2(cert2_for(&leaves[2])))
            .await
            .unwrap();

        let backfilled = timeout(Duration::from_secs(30), async {
            loop {
                {
                    let mut tx = client.read().await.unwrap();
                    if let Some(cert2) = tx.load_cert2(leaves[1].height()).await.unwrap() {
                        break cert2;
                    }
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("cert2 was not backfilled for the appended leaf");
        assert_eq!(backfilled.data.leaf_commit, cert2.data.leaf_commit);
    }

    #[apply(sql_dbs)]
    async fn test_scanner_backfills_fragmented_range<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // A server holding the full history 0..=20: leaves, blocks, and VID common.
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        let (leaves, common) = seed_chain::<Db, _>(&server, 20).await;

        let (port, _server_task) = serve_availability(server).await;

        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = FetchingDataSource::builder(client_db.storage().await.unwrap(), provider)
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .with_max_retry_interval(Duration::from_secs(1))
            .with_proactive_range_chunk_size(4)
            .build()
            .await
            .unwrap();

        // Seed the tip (so the scanner knows the block height) plus scattered mid-range heights.
        // The present fragments at 5, 10 and 15 shred the missing set the same way deduplicated
        // payloads do in production, so the scanner must complete many small chunk fetches. We do
        // NOT call get_* ourselves: the scanner alone must backfill.
        {
            let mut tx = client.write().await.unwrap();
            for n in [5usize, 10, 15, 20] {
                let l = &leaves[n];
                tx.insert_leaf(l).await.unwrap();
                let block =
                    BlockQueryData::<MockTypes>::new(l.header().clone(), MockPayload::genesis());
                tx.insert_block(&block).await.unwrap();
                let common =
                    VidCommonQueryData::<MockTypes>::new(l.header().clone(), common.clone());
                tx.insert_vid(&common, None).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        // The status cached before the seed committed is vacuously "fully synced" (an empty
        // database has nothing missing), so only trust a status whose ranges cover the seeded
        // tip.
        timeout(Duration::from_secs(60), async {
            loop {
                let status = client.sync_status().await.unwrap();
                if status.blocks.ranges.last().map(|r| r.end).unwrap_or(0) > 20
                    && status.is_fully_synced()
                {
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("scanner did not backfill the fragmented range");

        // Spot-check a backfilled height directly from storage so the read cannot itself fetch.
        let mut tx = client.read().await.unwrap();
        let block = tx.get_block(BlockId::<MockTypes>::Number(7)).await.unwrap();
        assert_eq!(block.height(), 7);
    }

    /// A peer that predates the ranges endpoints must still be usable: the ranges fetch falls back
    /// to the per-range endpoints, so catchup completes anyway.
    #[apply(sql_dbs)]
    async fn test_scanner_falls_back_without_ranges_endpoints<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        let (leaves, common) = seed_chain::<Db, _>(&server, 20).await;

        // No ranges routes, so every ranges request 404s or 405s and has to fall back.
        let (port, _server_task) = test_fixtures::serve_availability_without_ranges(server).await;

        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = FetchingDataSource::builder(client_db.storage().await.unwrap(), provider)
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .with_max_retry_interval(Duration::from_secs(1))
            .with_proactive_range_chunk_size(10)
            .build()
            .await
            .unwrap();

        {
            let mut tx = client.write().await.unwrap();
            for n in (1..=19usize).step_by(2).chain([20]) {
                let l = &leaves[n];
                tx.insert_leaf(l).await.unwrap();
                let block =
                    BlockQueryData::<MockTypes>::new(l.header().clone(), MockPayload::genesis());
                tx.insert_block(&block).await.unwrap();
                let common =
                    VidCommonQueryData::<MockTypes>::new(l.header().clone(), common.clone());
                tx.insert_vid(&common, None).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        timeout(Duration::from_secs(60), async {
            loop {
                let status = client.sync_status().await.unwrap();
                if status.blocks.ranges.last().map(|r| r.end).unwrap_or(0) > 20
                    && status.is_fully_synced()
                {
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("scanner did not fall back to per-range fetches");
    }

    /// The data source's ranges methods fetch what storage lacks from a peer, and resolve only
    /// once every requested height is present, in height order.
    #[apply(sql_dbs)]
    async fn test_ranges_fetch_on_miss<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        let (leaves, _) = seed_chain::<Db, _>(&server, 20).await;
        let (port, _server_task) = serve_availability(server).await;

        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = data_source(&client_db, &provider).await;
        // The client only fetches heights it knows the chain has reached.
        {
            let mut tx = client.write().await.unwrap();
            tx.insert_leaf(&leaves[20]).await.unwrap();
            tx.commit().await.unwrap();
        }

        let ranges = vec![2..4, 7..9];
        let fetch = client.get_leaf_ranges(ranges.clone()).await;
        assert!(fetch.is_pending());
        let fetched = fetch.with_timeout(Duration::from_secs(30)).await.unwrap();
        assert_eq!(
            fetched.iter().map(|l| l.height()).collect::<Vec<_>>(),
            [2, 3, 7, 8]
        );
        let blocks = client
            .get_block_ranges(ranges.clone())
            .await
            .with_timeout(Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(
            blocks.iter().map(|b| b.height()).collect::<Vec<_>>(),
            [2, 3, 7, 8]
        );
        let common = client
            .get_vid_common_ranges(ranges.clone())
            .await
            .with_timeout(Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(
            common.iter().map(|c| c.height()).collect::<Vec<_>>(),
            [2, 3, 7, 8]
        );

        // Everything fetched was stored, so the same ranges are now answered without a fetch.
        assert!(!client.get_leaf_ranges(ranges).await.is_pending());
    }

    /// A provider that cannot serve ranges requests at all must not stall the scanner: it falls back to
    /// fetching each chunk, and gets there as soon as the ranges fetch gives up rather than after
    /// the whole timeout.
    #[apply(sql_dbs)]
    async fn test_scanner_falls_back_without_ranges_providers<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        let (leaves, common) = seed_chain::<Db, _>(&server, 20).await;
        let (port, _server_task) = serve_availability(server).await;

        // Range providers only: a ranges request finds no provider and gives up at once.
        let provider = AnyProvider::<MockTypes>::default()
            .with_leaf_provider(trusted_provider(port))
            .with_leaf_range_provider(trusted_provider(port))
            .with_block_range_provider(trusted_provider(port))
            .with_vid_common_range_provider(trusted_provider(port));

        let client_db = Db::init().await;
        let client = FetchingDataSource::builder(client_db.storage().await.unwrap(), provider)
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .with_max_retry_interval(Duration::from_secs(1))
            .with_proactive_range_chunk_size(4)
            // Far longer than the test allows, so it can only pass by noticing the give-up.
            .with_proactive_fetch_timeout(Duration::from_secs(600))
            .build()
            .await
            .unwrap();

        // Seed the tip plus scattered heights, so the missing set is fragmented.
        {
            let mut tx = client.write().await.unwrap();
            for n in [5usize, 10, 15, 20] {
                let leaf = &leaves[n];
                tx.insert_leaf(leaf).await.unwrap();
                let block =
                    BlockQueryData::<MockTypes>::new(leaf.header().clone(), MockPayload::genesis());
                tx.insert_block(&block).await.unwrap();
                let vid =
                    VidCommonQueryData::<MockTypes>::new(leaf.header().clone(), common.clone());
                tx.insert_vid(&vid, None).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        timeout(Duration::from_secs(60), async {
            loop {
                let status = client.sync_status().await.unwrap();
                if status.blocks.ranges.last().map(|r| r.end).unwrap_or(0) > 20
                    && status.is_fully_synced()
                {
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("scanner did not fall back to per-chunk fetches");
    }

    /// The scanner must be able to backfill a fragmented range through the ranges endpoints alone.
    ///
    /// The server here serves no per-height or per-range route, so every object the client ends up
    /// with came from a ranges request.
    #[apply(sql_dbs)]
    async fn test_scanner_backfills_over_ranges_endpoints_only<Db: TestSqlDb>(
        _db: PhantomData<Db>,
    ) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        let (leaves, common) = seed_chain::<Db, _>(&server, 20).await;

        let (port, _server_task) = test_fixtures::serve(test_fixtures::app(
            test_fixtures::ranges_routes(std::sync::Arc::new(server)),
        ))
        .await;

        let client_db = Db::init().await;
        let provider = Provider::new(trusted_provider(port));
        let client = FetchingDataSource::builder(client_db.storage().await.unwrap(), provider)
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .with_max_retry_interval(Duration::from_secs(1))
            .with_proactive_range_chunk_size(10)
            .build()
            .await
            .unwrap();

        // Seed every odd height, so every gap is a single height: shorter than a chunk, and so
        // fetched by batching rather than by a per-chunk range request.
        {
            let mut tx = client.write().await.unwrap();
            for n in (1..=19usize).step_by(2).chain([20]) {
                let l = &leaves[n];
                tx.insert_leaf(l).await.unwrap();
                let block =
                    BlockQueryData::<MockTypes>::new(l.header().clone(), MockPayload::genesis());
                tx.insert_block(&block).await.unwrap();
                let common =
                    VidCommonQueryData::<MockTypes>::new(l.header().clone(), common.clone());
                tx.insert_vid(&common, None).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        timeout(Duration::from_secs(60), async {
            loop {
                let status = client.sync_status().await.unwrap();
                if status.blocks.ranges.last().map(|r| r.end).unwrap_or(0) > 20
                    && status.is_fully_synced()
                {
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("scanner did not backfill over the ranges endpoints");
    }

    /// Serves block ranges the way the light client does: VID common rides along with the
    /// blocks, and no request type serves VID on its own.
    #[derive(Clone, Debug)]
    struct VidPiggybackProvider(TrustedQueryServiceProvider);

    #[async_trait]
    impl ProviderTrait<MockTypes, BlockRangesRequest> for VidPiggybackProvider {
        async fn fetch(&self, req: BlockRangesRequest) -> Option<BlockRangesResponse<MockTypes>> {
            let blocks =
                ProviderTrait::<MockTypes, BlockRangesRequest>::fetch(&self.0, req.clone())
                    .await?
                    .blocks;
            let vid_common = ProviderTrait::<MockTypes, VidCommonRangesRequest>::fetch(
                &self.0,
                VidCommonRangesRequest(req.0),
            )
            .await?;
            Some(BlockRangesResponse { blocks, vid_common })
        }
    }

    /// The VID common riding along in a block ranges response must reach storage: the block ranges requests are the
    /// only VID source here, so catchup completes only if the piggybacked VID is stored. The
    /// VID-before-blocks store order is not pinned by this test; it only avoids redundant fetch
    /// attempts, since a VID scan that races the writes still converges through the passive
    /// per-height waits.
    #[apply(sql_dbs)]
    async fn test_block_ranges_backfill_vid<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;

        let (leaves, common) = seed_chain::<Db, _>(&server, 20).await;
        let (port, _server_task) = serve_availability(server).await;

        let provider = AnyProvider::<MockTypes>::default()
            .with_block_ranges_provider(VidPiggybackProvider(trusted_provider(port)));

        let client_db = Db::init().await;
        let client = FetchingDataSource::builder(client_db.storage().await.unwrap(), provider)
            .with_proactive_interval(Duration::from_secs(1))
            .with_sync_status_ttl(Duration::from_secs(1))
            .with_max_retry_interval(Duration::from_secs(1))
            .with_proactive_range_chunk_size(10)
            .build()
            .await
            .unwrap();

        // Every leaf is present, so no leaf provider is needed; blocks and VID are missing at the
        // even heights, the fragmented shape the ranges requests exist for.
        {
            let mut tx = client.write().await.unwrap();
            for (n, l) in leaves.iter().enumerate() {
                tx.insert_leaf(l).await.unwrap();
                if n % 2 == 1 || n == 20 {
                    let block = BlockQueryData::<MockTypes>::new(
                        l.header().clone(),
                        MockPayload::genesis(),
                    );
                    tx.insert_block(&block).await.unwrap();
                    let common =
                        VidCommonQueryData::<MockTypes>::new(l.header().clone(), common.clone());
                    tx.insert_vid(&common, None).await.unwrap();
                }
            }
            tx.commit().await.unwrap();
        }

        timeout(Duration::from_secs(60), async {
            loop {
                let status = client.sync_status().await.unwrap();
                if status.blocks.ranges.last().map(|r| r.end).unwrap_or(0) > 20
                    && status.is_fully_synced()
                {
                    break;
                }
                sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("VID was not backfilled from block ranges");

        // Read a backfilled VID common straight from storage, so the read cannot itself fetch.
        let mut tx = client.read().await.unwrap();
        let common = tx
            .get_vid_common(BlockId::<MockTypes>::Number(4))
            .await
            .unwrap();
        assert_eq!(common.height(), 4);
    }

    // A cert2 provider that cannot supply the cert2 must not short-circuit the backfill: the fetch
    // walks past it to a provider that has it. This covers both ways a provider fails to supply a
    // cert2: since a peer that responds "absent" 404s, `fetch_cert2` errors and the provider
    // returns `None`, the same outer-`None` a transport failure (`fail()`) produces here.
    #[apply(sql_dbs)]
    async fn test_cert2_fetch_walks_past_failing_peers<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;
        let leaf = v6_leaf(1).await;
        let tip = v6_leaf(2).await;
        let cert2 = cert2_for(&leaf);
        {
            let mut tx = server.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.insert_leaf(&tip).await.unwrap();
            tx.insert_cert2(leaf.height(), cert2.clone()).await.unwrap();
            tx.commit().await.unwrap();
        }
        let (port, _server_task) = serve_availability(server).await;

        // A healthy leaf provider (so the leaf fetch succeeds), and cert2 providers that are two
        // failing then one healthy: the failures must not short-circuit the cert2 backfill.
        let failing_a = TestProvider::new(trusted_provider(port));
        let failing_b = TestProvider::new(trusted_provider(port));
        failing_a.fail();
        failing_b.fail();
        let provider = AnyProvider::<MockTypes>::default()
            .with_leaf_provider(TestProvider::new(trusted_provider(port)))
            .with_cert2_provider(failing_a)
            .with_cert2_provider(failing_b)
            .with_cert2_provider(TestProvider::new(trusted_provider(port)));

        let client_db = Db::init().await;
        let client = builder(&client_db, &provider)
            .await
            .with_max_retry_interval(Duration::from_secs(1))
            .build()
            .await
            .unwrap();
        {
            let mut tx = client.write().await.unwrap();
            tx.insert_leaf(&tip).await.unwrap();
            tx.commit().await.unwrap();
        }

        client
            .get_leaf(leaf.height() as usize)
            .await
            .with_timeout(Duration::from_secs(30))
            .await
            .unwrap();
        let backfilled = timeout(Duration::from_secs(30), async {
            loop {
                {
                    let mut tx = client.read().await.unwrap();
                    if let Some(cert2) = tx.load_cert2(leaf.height()).await.unwrap() {
                        break cert2;
                    }
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("cert2 not backfilled while a peer had it");
        assert_eq!(backfilled.data.leaf_commit, cert2.data.leaf_commit);
    }

    // When no cert2 provider can answer, the backfill resolves and
    // stores nothing. The leaf is fetched from a healthy provider so its backfill callback fires
    // while the cert2 providers all fail.
    #[apply(sql_dbs)]
    async fn test_cert2_fetch_resolves_when_no_peer_has_it<Db: TestSqlDb>(_db: PhantomData<Db>) {
        let server_db = Db::init().await;
        let server = data_source(&server_db, &NoFetching).await;
        let leaf = v6_leaf(1).await;
        let tip = v6_leaf(2).await;
        {
            let mut tx = server.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.insert_leaf(&tip).await.unwrap();
            tx.commit().await.unwrap();
        }
        let (port, _server_task) = serve_availability(server).await;

        // Leaf provider is healthy; the only cert2 provider fails, so no cert2 fetch can be
        // answered. (with_leaf_provider, not with_provider, so the failing cert2 provider is the
        // sole entry in the cert2 list.)
        let failing_cert2 = TestProvider::new(trusted_provider(port));
        failing_cert2.fail();
        let provider = AnyProvider::<MockTypes>::default()
            .with_leaf_provider(TestProvider::new(trusted_provider(port)))
            .with_cert2_provider(failing_cert2);

        let client_db = Db::init().await;
        let client = builder(&client_db, &provider)
            .await
            .with_max_retry_interval(Duration::from_secs(1))
            .build()
            .await
            .unwrap();
        {
            let mut tx = client.write().await.unwrap();
            tx.insert_leaf(&tip).await.unwrap();
            tx.commit().await.unwrap();
        }

        // Fetching the leaf succeeds (via the healthy leaf provider) and fires the cert2 backfill,
        // whose providers all fail.
        client
            .get_leaf(leaf.height() as usize)
            .await
            .with_timeout(Duration::from_secs(30))
            .await
            .unwrap();

        sleep(Duration::from_secs(2)).await;

        // Nothing is stored, and the fetch resolved rather than dangling: no cert2 fetch is still in
        // progress. If cert2 retried forever, this request would still be in progress here.
        {
            let mut tx = client.read().await.unwrap();
            let cert2: Option<Certificate2<MockTypes>> =
                tx.load_cert2(leaf.height()).await.unwrap();
            assert!(
                cert2.is_none(),
                "no cert2 should be stored when no peer has it"
            );
        }
        assert!(
            !client.is_fetching_cert2(leaf.height()).await,
            "cert2 fetch should have resolved, not be left retrying"
        );
    }

    #[apply(sql_dbs)]
    async fn test_fetch_begin_failure<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .build()
            .await
            .unwrap();

        // Wait until a couple of blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(2).collect::<Vec<_>>().await;

        // Send the last leaf to the disconnected data source so it learns about the height.
        let last_leaf = leaves.last().unwrap();
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(last_leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Trigger a fetch of the first leaf; it should retry until it is able to determine
        // the leaf is fetchable and trigger the fetch.
        tracing::info!("fetch with transaction failure");
        data_source
            .as_ref()
            .fail_one_begin_read_only(FailableAction::Any)
            .await;
        assert_eq!(leaves[0], data_source.get_leaf(1).await.await);
    }

    #[apply(sql_dbs)]
    async fn test_fetch_load_failure_block<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .build()
            .await
            .unwrap();

        // Wait until a block is produced.
        let mut leaves = network.data_source().subscribe_leaves(1).await;
        let leaf = leaves.next().await.unwrap();

        // Send the leaf to the disconnected data source, so the corresponding block becomes
        // fetchable.
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(&leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Trigger a fetch of the block by hash; it should retry until it is able to determine the
        // leaf is available, thus the block is fetchable, trigger the fetch.
        //
        // Failing only on the `get_header` call here hits an edge case which is only possible when
        // fetching blocks: we successfully determine that the object is not available locally and
        // that it might exist, so we actually call `active_fetch` to try and get it. If we then
        // fail to load the header and erroneously treat this as the header not being available, we
        // will give up and consider the object unfetchable (since the next step would be to fetch
        // the corresponding leaf, but we cannot do this with just a block hash).
        //
        // Thus, this test will only pass if we correctly retry the `active_fetch` until we are
        // successfully able to load the header from storage and determine that the block is
        // fetchable.
        tracing::info!("fetch with read failure");
        data_source
            .as_ref()
            .fail_one_read(FailableAction::GetHeader)
            .await;
        let fetch = data_source.get_block(leaf.block_hash()).await;

        // Give some time for a few reads to fail before letting them succeed.
        sleep(Duration::from_secs(2)).await;
        data_source.as_ref().pass().await;

        let block: BlockQueryData<MockTypes> = fetch.await;
        assert_eq!(block.hash(), leaf.block_hash());
    }

    #[apply(sql_dbs)]
    async fn test_fetch_load_failure_tx<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided a block containing the transaction.
        let tx = mock_transaction(vec![1, 2, 3]);
        let network = peer_with_transaction(tx.clone()).await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .build()
            .await
            .unwrap();

        // Find the block the peer decided the transaction in.
        let tx = network
            .data_source()
            .get_block_containing_transaction(tx.commit())
            .await
            .await;

        // Send the block containing the transaction to the disconnected data source.
        {
            let leaf = network
                .data_source()
                .get_leaf(tx.transaction.block_height() as usize)
                .await
                .await;
            let block = network
                .data_source()
                .get_block(tx.transaction.block_height() as usize)
                .await
                .await;
            let mut tx = data_source.write().await.unwrap();
            tx.insert_leaf(&leaf).await.unwrap();
            tx.insert_block(&block).await.unwrap();
            tx.commit().await.unwrap();
        }

        // Check that the transaction is there.
        tracing::info!("fetch success");
        assert_eq!(
            tx,
            data_source
                .get_block_containing_transaction(tx.transaction.hash())
                .await
                .await
        );

        // Fetch the transaction with storage failures.
        //
        // Failing only one read here hits an edge case that only exists for unfetchable objects
        // (e.g. transactions). This will cause the initial aload of the transaction to fail, but,
        // if we erroneously treat this load failure as the transaction being missing, we will
        // succeed in calling `fetch`, since subsequent loads succeed. However, since a transaction
        // is not active-fetchable, no active fetch will actually be spawned, and this fetch will
        // never resolve.
        //
        // Thus, the test should only pass if we correctly retry the initial load until it succeeds
        // and we discover that the transaction doesn't need to be fetched at all.
        tracing::info!("fetch with read failure");
        data_source
            .as_ref()
            .fail_one_read(FailableAction::Any)
            .await;
        let fetch = data_source
            .get_block_containing_transaction(tx.transaction.hash())
            .await;

        assert_eq!(tx, fetch.await);
    }

    #[apply(sql_dbs)]
    async fn test_stream_begin_failure<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .with_range_chunk_size(3)
            .build()
            .await
            .unwrap();

        // Wait until a few blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(5).collect::<Vec<_>>().await;

        // Send the last leaf to the disconnected data source so it learns about the height.
        let last_leaf = leaves.last().unwrap();
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(last_leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Stream the leaves; it should retry until it is able to determine each leaf is fetchable
        // and trigger the fetch.
        tracing::info!("stream with transaction failure");
        data_source
            .as_ref()
            .fail_one_begin_read_only(FailableAction::Any)
            .await;
        assert_eq!(
            leaves,
            data_source
                .subscribe_leaves(1)
                .await
                .take(5)
                .collect::<Vec<_>>()
                .await
        );
    }

    #[apply(sql_dbs)]
    async fn test_stream_load_failure<Db: TestSqlDb>(_db: PhantomData<Db>) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .with_range_chunk_size(3)
            .build()
            .await
            .unwrap();

        // Wait until a few blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(5).collect::<Vec<_>>().await;

        // Send the last leaf to the disconnected data source, so the blocks becomes fetchable.
        let last_leaf = leaves.last().unwrap();
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(last_leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Stream the blocks with a period of database failures.
        tracing::info!("stream with read failure");
        data_source.as_ref().fail_reads(FailableAction::Any).await;
        let fetches = data_source
            .get_block_range(1..=5)
            .await
            .collect::<Vec<_>>()
            .await;

        // Give some time for a few reads to fail before letting them succeed.
        sleep(Duration::from_secs(2)).await;
        data_source.as_ref().pass().await;

        for (leaf, fetch) in leaves.iter().zip(fetches) {
            let block: BlockQueryData<MockTypes> = fetch.await;
            assert_eq!(block.hash(), leaf.block_hash());
        }
    }

    enum MetadataType {
        Payload,
        Vid,
    }

    async fn test_metadata_stream_begin_failure_helper<Db: TestSqlDb>(stream: MetadataType) {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Start a data source which is not receiving events from consensus, only from a peer.
        let provider = Provider::new(TrustedQueryServiceProvider::new(
            format!("http://localhost:{port}").parse().unwrap(),
        ));
        let db = Db::init().await;
        let storage = FailStorage::from(db.storage().await.unwrap());
        let data_source = FetchingDataSource::builder(storage, provider)
            .disable_proactive_fetching()
            .disable_aggregator()
            .with_min_retry_interval(Duration::from_millis(100))
            .with_range_chunk_size(3)
            .build()
            .await
            .unwrap();

        // Wait until a few blocks are produced.
        let leaves = network.data_source().subscribe_leaves(1).await;
        let leaves = leaves.take(3).collect::<Vec<_>>().await;

        // Send the last leaf to the disconnected data source, so the blocks becomes fetchable.
        let last_leaf = leaves.last().unwrap();
        let mut tx = data_source.write().await.unwrap();
        tx.insert_leaf(last_leaf).await.unwrap();
        tx.commit().await.unwrap();

        // Send the first object to the disconnected data source, so we hit all the cases:
        // * leaf present but not full object (from the last leaf)
        // * full object present but inaccessible due to storage failures (first object)
        // * nothing present (middle object)
        let leaf = network.data_source().get_leaf(1).await.await;
        let block = network.data_source().get_block(1).await.await;
        let vid = network.data_source().get_vid_common(1).await.await;
        data_source
            .append(BlockInfo::new(leaf, Some(block), Some(vid), None))
            .await
            .unwrap();

        // Stream the objects with a period of database failures.
        tracing::info!("stream with transaction failure");
        data_source
            .as_ref()
            .fail_begins_read_only(FailableAction::Any)
            .await;
        match stream {
            MetadataType::Payload => {
                let payloads = data_source.subscribe_payload_metadata(1).await.take(3);

                // Give some time for a few reads to fail before letting them succeed.
                sleep(Duration::from_secs(2)).await;
                tracing::info!("stop failing transactions");
                data_source.as_ref().pass().await;

                let payloads = payloads.collect::<Vec<_>>().await;
                for (leaf, payload) in leaves.iter().zip(payloads) {
                    assert_eq!(payload.block_hash, leaf.block_hash());
                }
            },
            MetadataType::Vid => {
                let vids = data_source.subscribe_vid_common_metadata(1).await.take(3);

                // Give some time for a few reads to fail before letting them succeed.
                sleep(Duration::from_secs(2)).await;
                tracing::info!("stop failing transactions");
                data_source.as_ref().pass().await;

                let vids = vids.collect::<Vec<_>>().await;
                for (leaf, vid) in leaves.iter().zip(vids) {
                    assert_eq!(vid.block_hash, leaf.block_hash());
                }
            },
        }
    }

    #[apply(sql_dbs)]
    async fn test_metadata_stream_begin_failure_payload<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_metadata_stream_begin_failure_helper::<Db>(MetadataType::Payload).await
    }

    #[apply(sql_dbs)]
    async fn test_metadata_stream_begin_failure_vid<Db: TestSqlDb>(_db: PhantomData<Db>) {
        test_metadata_stream_begin_failure_helper::<Db>(MetadataType::Vid).await
    }

    #[tokio::test(flavor = "multi_thread")]
    #[test_log::test]
    async fn test_ranged_fetch() {
        // Create a peer that has already decided some blocks.
        let network = peer().await;

        // Start a web server that the non-consensus node can use to fetch blocks.
        let (port, _server) = serve_availability(network.data_source()).await;

        // Wait for a few blocks to be produced.
        let leaves = network
            .data_source()
            .subscribe_leaves(0)
            .await
            .take(5)
            .collect::<Vec<_>>()
            .await;
        let blocks = network
            .data_source()
            .subscribe_blocks(0)
            .await
            .take(5)
            .collect::<Vec<_>>()
            .await;
        let vid = network
            .data_source()
            .subscribe_vid_common(0)
            .await
            .take(5)
            .collect::<Vec<_>>()
            .await;

        // Connect a fetching provider.
        let provider =
            TrustedQueryServiceProvider::new(format!("http://localhost:{port}").parse().unwrap());

        // Make ranged requests.
        tracing::info!("fetch leaf range");
        assert_eq!(
            provider
                .fetch(LeafRangeRequest { start: 0, end: 5 })
                .await
                .unwrap(),
            leaves
        );
        tracing::info!("fetch block range");
        assert_eq!(
            ProviderTrait::<MockTypes, _>::fetch(&provider, BlockRangeRequest { start: 0, end: 5 })
                .await
                .unwrap(),
            blocks
        );
        tracing::info!("fetch VID common range");
        assert_eq!(
            ProviderTrait::<MockTypes, _>::fetch(
                &provider,
                VidCommonRangeRequest { start: 0, end: 5 }
            )
            .await
            .unwrap(),
            vid
        );
    }

    /// A test server which does not support ranged VID common requests.
    async fn old_server() -> (u16, JoinHandle<()>) {
        async fn get_vid_common(headers: HeaderMap, Path(height): Path<u64>) -> Response {
            let mut common = VidCommonQueryData::<MockTypes>::genesis(
                &Default::default(),
                &Default::default(),
                TEST_VERSIONS.test.base,
            )
            .await;
            common.height = height;
            test_fixtures::respond(&headers, Ok(common))
        }

        let api = Router::new().route("/vid/common/{height}", get(get_vid_common));
        test_fixtures::serve(test_fixtures::app(api)).await
    }

    #[tokio::test]
    #[test_log::test]
    async fn test_vid_common_fallback() {
        let (port, _server) = old_server().await;
        let provider =
            TrustedQueryServiceProvider::new(format!("http://localhost:{port}").parse().unwrap());

        // First fetch a range of VID common one by one, to get a ground truth.
        let common = try_join_all((0..5).map(|i| {
            provider
                .client
                .get::<VidCommonQueryData<MockTypes>>(&format!("availability/vid/common/{i}"))
                .send()
        }))
        .await
        .unwrap();

        // Now fetch the whole thing as a range.
        let req = VidCommonRangeRequest { start: 0, end: 5 };
        assert_eq!(
            common.as_slice(),
            provider.fetch_vid_common_range(req).await.unwrap().as_ref()
        );
    }
}
