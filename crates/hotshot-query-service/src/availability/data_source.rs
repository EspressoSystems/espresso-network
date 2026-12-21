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

use std::ops::{Bound, Range, RangeBounds};

use async_trait::async_trait;
use futures::{
    future::Future,
    stream::{BoxStream, StreamExt},
};
pub use hotshot_query_service_types::availability::{BlockId, LeafId};
pub use hotshot_types::simple_certificate::Certificate2;
use hotshot_types::{data::VidShare, traits::node_implementation::NodeType};

use super::{
    BlockWithTransaction,
    fetch::Fetch,
    query_data::{
        BlockQueryData, LeafQueryData, PayloadMetadata, PayloadQueryData, QueryableHeader,
        QueryablePayload, TransactionHash, VidCommonMetadata, VidCommonQueryData,
    },
};
use crate::{Header, Payload, types::HeightIndexed};

pub type FetchStream<T> = BoxStream<'static, Fetch<T>>;

/// An interface for querying a HotShot blockchain.
///
/// This interface provides expressive queries over all the data which is made available by HotShot
/// consensus. The data exposed by this interface consists entirely of _normative_ data: data which
/// every correct HotShot node or light client will agree on, and which is guaranteed by consensus
/// to be immutable. This immutability has an interesting consequence: all of the methods exposed by
/// this trait are _pure_: given equivalent inputs, the same method will always return equivalent
/// outputs[^1].
///
/// This purity property has a further consequence: none of the methods defined here can fail! Even
/// if you query for a block at a position past the end of the current chain -- a block which does
/// not exist yet -- the query will not fail. It will return an in-progress [`Fetch`] which, when it
/// finally does resolve, resolves to the unique block at that position in the chain. All subsequent
/// queries for the same position will eventually resolve to the same block.
///
/// In other words, the abstraction is that of an infinitely long chain which exists statically, in
/// its entirety, at all times. In reality, of course, this chain is being produced incrementally
/// and has a finite length at any given time. But all this means is that some queries may take a
/// long time to resolve while others may resolve immediately.
///
/// [^1]: The data returned by these methods are wrapped in [`Fetch`], which does not implement
///       [`PartialEq]`. So to speak of equivalent outputs, we need to define an equivalence
///       relation on [`Fetch<T>`]. The relation we will use is defined when `T: PartialEq`, and
///       defines two fetches `f1` and `f2` as equivalent when `f1.await == f2.await`. That is,
///       depending on when you call a certain method, you may or may not get a response
///       immediately. But whenever you do get the data you requested, it is unique for that
///       combination of inputs.
#[async_trait]
pub trait AvailabilityDataSource<Types: NodeType>
where
    Header<Types>: QueryableHeader<Types>,
    Payload<Types>: QueryablePayload<Types>,
{
    async fn get_leaf<ID>(&self, id: ID) -> Fetch<LeafQueryData<Types>>
    where
        ID: Into<LeafId<Types>> + Send + Sync;

    async fn get_header<ID>(&self, id: ID) -> Fetch<Header<Types>>
    where
        ID: Into<BlockId<Types>> + Send + Sync;

    async fn get_block<ID>(&self, id: ID) -> Fetch<BlockQueryData<Types>>
    where
        ID: Into<BlockId<Types>> + Send + Sync;

    async fn get_payload<ID>(&self, id: ID) -> Fetch<PayloadQueryData<Types>>
    where
        ID: Into<BlockId<Types>> + Send + Sync;

    async fn get_payload_metadata<ID>(&self, id: ID) -> Fetch<PayloadMetadata<Types>>
    where
        ID: Into<BlockId<Types>> + Send + Sync;

    async fn get_vid_common<ID>(&self, id: ID) -> Fetch<VidCommonQueryData<Types>>
    where
        ID: Into<BlockId<Types>> + Send + Sync;

    async fn get_vid_common_metadata<ID>(&self, id: ID) -> Fetch<VidCommonMetadata<Types>>
    where
        ID: Into<BlockId<Types>> + Send + Sync;

    async fn get_leaf_range<R>(&self, range: R) -> FetchStream<LeafQueryData<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    async fn get_header_range<R>(&self, range: R) -> FetchStream<Header<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    async fn get_block_range<R>(&self, range: R) -> FetchStream<BlockQueryData<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    async fn get_payload_range<R>(&self, range: R) -> FetchStream<PayloadQueryData<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    async fn get_payload_metadata_range<R>(&self, range: R) -> FetchStream<PayloadMetadata<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    async fn get_vid_common_range<R>(&self, range: R) -> FetchStream<VidCommonQueryData<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    async fn get_vid_common_metadata_range<R>(
        &self,
        range: R,
    ) -> FetchStream<VidCommonMetadata<Types>>
    where
        R: RangeBounds<usize> + Send + 'static;

    /// Objects for a set of height ranges, as one fetch that resolves once every height is
    /// present, in ascending height order.
    ///
    /// Missing heights are fetched from peers as the range methods do, but as one request for the
    /// whole set rather than one per height.
    async fn get_leaf_ranges(&self, ranges: Vec<Range<u64>>) -> Fetch<Vec<LeafQueryData<Types>>>;
    async fn get_block_ranges(&self, ranges: Vec<Range<u64>>) -> Fetch<Vec<BlockQueryData<Types>>>;
    async fn get_vid_common_ranges(
        &self,
        ranges: Vec<Range<u64>>,
    ) -> Fetch<Vec<VidCommonQueryData<Types>>>;

    async fn get_leaf_range_rev(
        &self,
        start: Bound<usize>,
        end: usize,
    ) -> FetchStream<LeafQueryData<Types>>;

    async fn get_block_range_rev(
        &self,
        start: Bound<usize>,
        end: usize,
    ) -> FetchStream<BlockQueryData<Types>>;

    async fn get_payload_range_rev(
        &self,
        start: Bound<usize>,
        end: usize,
    ) -> FetchStream<PayloadQueryData<Types>>;

    async fn get_payload_metadata_range_rev(
        &self,
        start: Bound<usize>,
        end: usize,
    ) -> FetchStream<PayloadMetadata<Types>>;

    async fn get_vid_common_range_rev(
        &self,
        start: Bound<usize>,
        end: usize,
    ) -> FetchStream<VidCommonQueryData<Types>>;

    async fn get_vid_common_metadata_range_rev(
        &self,
        start: Bound<usize>,
        end: usize,
    ) -> FetchStream<VidCommonMetadata<Types>>;

    async fn get_block_containing_transaction(
        &self,
        h: TransactionHash<Types>,
    ) -> Fetch<BlockWithTransaction<Types>>;

    async fn subscribe_blocks(&self, from: usize) -> BoxStream<'static, BlockQueryData<Types>> {
        self.get_block_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn subscribe_payloads(&self, from: usize) -> BoxStream<'static, PayloadQueryData<Types>> {
        self.get_payload_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn subscribe_payload_metadata(
        &self,
        from: usize,
    ) -> BoxStream<'static, PayloadMetadata<Types>> {
        self.get_payload_metadata_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn subscribe_leaves(&self, from: usize) -> BoxStream<'static, LeafQueryData<Types>> {
        self.get_leaf_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn subscribe_headers(&self, from: usize) -> BoxStream<'static, Header<Types>> {
        self.get_header_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn subscribe_vid_common(
        &self,
        from: usize,
    ) -> BoxStream<'static, VidCommonQueryData<Types>> {
        self.get_vid_common_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn subscribe_vid_common_metadata(
        &self,
        from: usize,
    ) -> BoxStream<'static, VidCommonMetadata<Types>> {
        self.get_vid_common_metadata_range(from..)
            .await
            .then(Fetch::resolve)
            .boxed()
    }

    async fn get_cert2(&self, height: u64) -> Fetch<Certificate2<Types>>;
}

/// Information about a block.
///
/// This type encapsulate all the information we might have about a decided HotShot block:
/// * The leaf, including a header and consensus metadata
/// * The block itself, which may be missing if this node did not receive a DA proposal for this
///   block
/// * VID common and a unique VID share, which may be missing if this node did not receive a VID
///   share for this block
#[derive(Clone, Debug)]
pub struct BlockInfo<Types: NodeType> {
    pub leaf: LeafQueryData<Types>,
    pub block: Option<BlockQueryData<Types>>,
    pub vid_common: Option<VidCommonQueryData<Types>>,
    pub vid_share: Option<VidShare>,
    /// New protocol finality certificate, present at heights finalized by cert2.
    pub cert2: Option<Certificate2<Types>>,
}

impl<Types: NodeType> From<LeafQueryData<Types>> for BlockInfo<Types> {
    fn from(leaf: LeafQueryData<Types>) -> Self {
        Self::new(leaf, None, None, None)
    }
}

impl<Types: NodeType> HeightIndexed for BlockInfo<Types> {
    fn height(&self) -> u64 {
        self.leaf.height()
    }
}

impl<Types: NodeType> BlockInfo<Types> {
    pub fn new(
        leaf: LeafQueryData<Types>,
        block: Option<BlockQueryData<Types>>,
        vid_common: Option<VidCommonQueryData<Types>>,
        vid_share: Option<VidShare>,
    ) -> Self {
        Self {
            leaf,
            block,
            vid_common,
            vid_share,
            cert2: None,
        }
    }

    pub fn with_cert2(mut self, cert2: Certificate2<Types>) -> Self {
        self.cert2 = Some(cert2);
        self
    }
}

pub trait UpdateAvailabilityData<Types: NodeType> {
    /// Append information about a new block to the database.
    fn append(&self, info: BlockInfo<Types>) -> impl Send + Future<Output = anyhow::Result<()>>;

    /// Append a payload for a block whose leaf was already decided without one.
    ///
    /// Decide events in the new protocol may arrive before VID reconstruction has produced the
    /// block payload. When the payload eventually becomes available the data source uses this
    /// method to fill it in, notifying any pending fetchers. Implementations that don't track
    /// blocks (e.g. metrics-only) may leave the default no-op.
    ///
    /// The block comes from a reconstruction event for a view that may never be decided, so
    /// implementations must verify that it matches the decided leaf at the same height before
    /// storing it.
    fn append_payload(
        &self,
        _block: BlockQueryData<Types>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async { Ok(()) }
    }

    /// Append a cert2 for a block whose leaf was already decided without it.
    ///
    /// A decide carries a cert2 only for its newest leaf, so the older leaves of a batch are
    /// stored without one. Consensus may still obtain a cert2 of such a leaf afterwards, and the
    /// data source uses this method to store it, notifying any pending fetchers. A proof of the
    /// leaf's finality is then the leaf and this cert2, with no chain to a later one.
    /// Implementations that don't track cert2s may leave the default no-op.
    ///
    /// Implementations must verify that the cert2 names the decided leaf at its height before
    /// storing it.
    fn append_cert2(
        &self,
        _cert2: Certificate2<Types>,
    ) -> impl Send + Future<Output = anyhow::Result<()>> {
        async { Ok(()) }
    }
}
