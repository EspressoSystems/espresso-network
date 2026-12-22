//! The v1 availability routes.
//!
//! Leaves, headers, VID common data, blocks, payloads, block summaries and certificates are served.
//! Transactions and namespace proofs are not yet. Blocks and payloads carry their bytes inline, as
//! v1 has no other form, so they pass through the API service.

use std::ops::Range;

use espresso_api::{
    error::AvailabilityError,
    v1::{AvailabilityApi, BlockId, HotShotAvailabilityApi, LeafId, PayloadId},
};
use espresso_types::{
    NamespaceProofQueryData, SeqTypes, StateCertQueryDataV1, StateCertQueryDataV2,
    v0_3::AvidMIncorrectEncodingNsProof,
};
use futures::stream::BoxStream;
use hotshot_query_service_types::{
    Header,
    availability::{
        BlockQueryData, BlockSummaryQueryData, LeafQueryData, Limits, PayloadQueryData,
        TransactionQueryData, TransactionWithProofQueryData, VidCommonQueryData,
    },
};
use hotshot_types::simple_certificate::Certificate2;

use super::{V1, enforce_range, error, not_served, until_error};
use crate::{
    availability::{LARGE_RANGE_LIMIT, SMALL_RANGE_LIMIT, block_summary},
    reader::Wait,
    request::{BlockKey, parse},
};

#[tonic::async_trait]
impl HotShotAvailabilityApi for V1 {
    async fn get_leaf(&self, id: LeafId) -> anyhow::Result<LeafQueryData<SeqTypes>> {
        let key = match id {
            LeafId::Height(height) => BlockKey::Height(height),
            LeafId::Hash(hash) => BlockKey::Leaf(parse(&hash, "hash").map_err(error)?),
        };
        let reader = &self.0.reader;
        let height = reader.height(&key).await.map_err(error)?;
        reader.leaf(height, Wait::Briefly).await.map_err(error)
    }

    async fn get_leaf_range(
        &self,
        from: usize,
        until: usize,
    ) -> anyhow::Result<Vec<LeafQueryData<SeqTypes>>> {
        let range = enforce_range(from, until, SMALL_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], SMALL_RANGE_LIMIT, |reader, height| async move {
                reader.leaf(height, Wait::Briefly).await
            })
            .await
            .map_err(error)
    }

    async fn get_header(&self, id: BlockId) -> anyhow::Result<Header<SeqTypes>> {
        let reader = &self.0.reader;
        let height = reader.height(&block_key(id)?).await.map_err(error)?;
        let item = reader.item(height, Wait::Briefly).await.map_err(error)?;
        Ok(item.proposal.block_header().clone())
    }

    /// Headers count as large objects here, as in main's API.
    async fn get_header_range(
        &self,
        from: usize,
        until: usize,
    ) -> anyhow::Result<Vec<Header<SeqTypes>>> {
        let range = enforce_range(from, until, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], LARGE_RANGE_LIMIT, |reader, height| async move {
                let item = reader.item(height, Wait::Briefly).await?;
                Ok(item.proposal.block_header().clone())
            })
            .await
            .map_err(error)
    }

    async fn get_block(&self, id: BlockId) -> anyhow::Result<BlockQueryData<SeqTypes>> {
        let reader = &self.0.reader;
        let height = reader.height(&block_key(id)?).await.map_err(error)?;
        reader.block(height, Wait::Briefly).await.map_err(error)
    }

    async fn get_block_range(
        &self,
        from: usize,
        until: usize,
    ) -> anyhow::Result<Vec<BlockQueryData<SeqTypes>>> {
        let range = enforce_range(from, until, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], LARGE_RANGE_LIMIT, |reader, height| async move {
                reader.block(height, Wait::Briefly).await
            })
            .await
            .map_err(error)
    }

    async fn get_payload(&self, id: PayloadId) -> anyhow::Result<PayloadQueryData<SeqTypes>> {
        let key = match id {
            PayloadId::Height(height) => BlockKey::Height(height),
            PayloadId::Hash(hash) => BlockKey::Payload(parse(&hash, "hash").map_err(error)?),
            PayloadId::BlockHash(hash) => {
                BlockKey::Header(parse(&hash, "block hash").map_err(error)?)
            },
        };
        let reader = &self.0.reader;
        let height = reader.height(&key).await.map_err(error)?;
        let block = reader.block(height, Wait::Briefly).await.map_err(error)?;
        Ok(block.into())
    }

    async fn get_payload_range(
        &self,
        from: usize,
        until: usize,
    ) -> anyhow::Result<Vec<PayloadQueryData<SeqTypes>>> {
        let range = enforce_range(from, until, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], LARGE_RANGE_LIMIT, |reader, height| async move {
                Ok(reader.block(height, Wait::Briefly).await?.into())
            })
            .await
            .map_err(error)
    }

    async fn get_vid_common(&self, id: BlockId) -> anyhow::Result<VidCommonQueryData<SeqTypes>> {
        let reader = &self.0.reader;
        let height = reader.height(&block_key(id)?).await.map_err(error)?;
        reader
            .vid_common(height, Wait::Briefly)
            .await
            .map_err(error)
    }

    async fn get_vid_common_range(
        &self,
        from: usize,
        until: usize,
    ) -> anyhow::Result<Vec<VidCommonQueryData<SeqTypes>>> {
        let range = enforce_range(from, until, SMALL_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], SMALL_RANGE_LIMIT, |reader, height| async move {
                reader.vid_common(height, Wait::Briefly).await
            })
            .await
            .map_err(error)
    }

    async fn get_leaf_ranges(
        &self,
        ranges: Vec<Range<u64>>,
    ) -> anyhow::Result<Vec<LeafQueryData<SeqTypes>>> {
        let ranges = validate_ranges(ranges, SMALL_RANGE_LIMIT)?;
        self.0
            .read_ranges(ranges, SMALL_RANGE_LIMIT, |reader, height| async move {
                reader.leaf(height, Wait::Briefly).await
            })
            .await
            .map_err(error)
    }

    async fn get_block_ranges(
        &self,
        ranges: Vec<Range<u64>>,
    ) -> anyhow::Result<Vec<BlockQueryData<SeqTypes>>> {
        let ranges = validate_ranges(ranges, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges(ranges, LARGE_RANGE_LIMIT, |reader, height| async move {
                reader.block(height, Wait::Briefly).await
            })
            .await
            .map_err(error)
    }

    async fn get_vid_common_ranges(
        &self,
        ranges: Vec<Range<u64>>,
    ) -> anyhow::Result<Vec<VidCommonQueryData<SeqTypes>>> {
        let ranges = validate_ranges(ranges, SMALL_RANGE_LIMIT)?;
        self.0
            .read_ranges(ranges, SMALL_RANGE_LIMIT, |reader, height| async move {
                reader.vid_common(height, Wait::Briefly).await
            })
            .await
            .map_err(error)
    }

    async fn get_transaction_by_position(
        &self,
        _: u64,
        _: u64,
    ) -> anyhow::Result<TransactionQueryData<SeqTypes>> {
        Err(not_served("transactions in v1 yet"))
    }

    async fn get_transaction_by_hash(
        &self,
        _: String,
    ) -> anyhow::Result<TransactionQueryData<SeqTypes>> {
        Err(not_served("transactions in v1 yet"))
    }

    async fn get_transaction_proof_by_position(
        &self,
        _: u64,
        _: u64,
    ) -> anyhow::Result<TransactionWithProofQueryData<SeqTypes>> {
        Err(not_served("transaction proofs in v1 yet"))
    }

    async fn get_transaction_proof_by_hash(
        &self,
        _: String,
    ) -> anyhow::Result<TransactionWithProofQueryData<SeqTypes>> {
        Err(not_served("transaction proofs in v1 yet"))
    }

    async fn get_block_summary(
        &self,
        height: usize,
    ) -> anyhow::Result<BlockSummaryQueryData<SeqTypes>> {
        block_summary(self.0.reader.clone(), height as u64)
            .await
            .map_err(error)
    }

    async fn get_block_summary_range(
        &self,
        from: usize,
        until: usize,
    ) -> anyhow::Result<Vec<BlockSummaryQueryData<SeqTypes>>> {
        let range = enforce_range(from, until, LARGE_RANGE_LIMIT)?;
        self.0
            .read_ranges([range], LARGE_RANGE_LIMIT, block_summary)
            .await
            .map_err(error)
    }

    async fn get_limits(&self) -> anyhow::Result<Limits> {
        Ok(Limits {
            small_object_range_limit: SMALL_RANGE_LIMIT as usize,
            large_object_range_limit: LARGE_RANGE_LIMIT as usize,
        })
    }

    async fn get_cert2(&self, height: u64) -> anyhow::Result<Option<Certificate2<SeqTypes>>> {
        self.0.cert2(height).await.map_err(error)
    }

    async fn stream_leaves(
        &self,
        from: usize,
    ) -> anyhow::Result<BoxStream<'static, LeafQueryData<SeqTypes>>> {
        let leaves = self
            .0
            .reader
            .stream(from as u64, |reader, height| async move {
                reader.leaf(height, Wait::Forever).await
            });
        Ok(until_error(leaves))
    }

    async fn stream_headers(
        &self,
        from: usize,
    ) -> anyhow::Result<BoxStream<'static, Header<SeqTypes>>> {
        let headers = self
            .0
            .reader
            .stream(from as u64, |reader, height| async move {
                let item = reader.item(height, Wait::Forever).await?;
                Ok(item.proposal.block_header().clone())
            });
        Ok(until_error(headers))
    }

    async fn stream_blocks(
        &self,
        from: usize,
    ) -> anyhow::Result<BoxStream<'static, BlockQueryData<SeqTypes>>> {
        let blocks = self
            .0
            .reader
            .stream(from as u64, |reader, height| async move {
                reader.block(height, Wait::Forever).await
            });
        Ok(until_error(blocks))
    }

    async fn stream_payloads(
        &self,
        from: usize,
    ) -> anyhow::Result<BoxStream<'static, PayloadQueryData<SeqTypes>>> {
        let payloads = self
            .0
            .reader
            .stream(from as u64, |reader, height| async move {
                Ok(reader.block(height, Wait::Forever).await?.into())
            });
        Ok(until_error(payloads))
    }

    async fn stream_vid_common(
        &self,
        from: usize,
    ) -> anyhow::Result<BoxStream<'static, VidCommonQueryData<SeqTypes>>> {
        let commons = self
            .0
            .reader
            .stream(from as u64, |reader, height| async move {
                reader.vid_common(height, Wait::Forever).await
            });
        Ok(until_error(commons))
    }

    async fn stream_transactions(
        &self,
        _: usize,
        _: Option<u32>,
    ) -> anyhow::Result<BoxStream<'static, TransactionQueryData<SeqTypes>>> {
        Err(not_served("transactions in v1 yet"))
    }
}

#[tonic::async_trait]
impl AvailabilityApi for V1 {
    async fn get_namespace_proof(
        &self,
        _: BlockId,
        _: u32,
    ) -> anyhow::Result<NamespaceProofQueryData> {
        Err(not_served("namespace proofs in v1 yet"))
    }

    async fn get_namespace_proof_range(
        &self,
        _: u64,
        _: u64,
        _: u32,
    ) -> anyhow::Result<Vec<NamespaceProofQueryData>> {
        Err(not_served("namespace proofs in v1 yet"))
    }

    async fn stream_namespace_proofs(
        &self,
        _: usize,
        _: u32,
    ) -> anyhow::Result<BoxStream<'static, NamespaceProofQueryData>> {
        Err(not_served("namespace proofs in v1 yet"))
    }

    async fn get_incorrect_encoding_proof(
        &self,
        _: BlockId,
        _: u32,
    ) -> anyhow::Result<AvidMIncorrectEncodingNsProof> {
        Err(not_served("incorrect encoding proofs"))
    }

    async fn get_state_cert(&self, epoch: u64) -> anyhow::Result<StateCertQueryDataV1<SeqTypes>> {
        let cert = self.0.state_cert(epoch).await.map_err(error)?;
        Ok(StateCertQueryDataV1::from(cert))
    }

    async fn get_state_cert_v2(
        &self,
        epoch: u64,
    ) -> anyhow::Result<StateCertQueryDataV2<SeqTypes>> {
        self.0.state_cert(epoch).await.map_err(error)
    }
}

/// The block `id` names.
fn block_key(id: BlockId) -> anyhow::Result<BlockKey> {
    Ok(match id {
        BlockId::Height(height) => BlockKey::Height(height),
        BlockId::Hash(hash) => BlockKey::Header(parse(&hash, "hash").map_err(error)?),
        BlockId::PayloadHash(hash) => {
            BlockKey::Payload(parse(&hash, "payload hash").map_err(error)?)
        },
    })
}

/// `ranges` if they are ascending, disjoint and not empty, and cover at most `limit` heights, as
/// main's API requires of a ranges request.
fn validate_ranges(ranges: Vec<Range<u64>>, limit: u64) -> anyhow::Result<Vec<Range<u64>>> {
    let bad_request = |message: String| anyhow::Error::from(AvailabilityError::BadRequest(message));
    let exceeded = || {
        let message = format!("ranges cover more than {limit} heights");
        anyhow::Error::from(AvailabilityError::RangeExceeded(message))
    };
    let mut total = 0u64;
    for range in &ranges {
        if range.is_empty() {
            return Err(bad_request(format!(
                "empty or inverted range {}..{}",
                range.start, range.end
            )));
        }
        // Main's API binds heights as i64.
        if range.end > i64::MAX as u64 {
            return Err(bad_request(format!("height {} out of range", range.end)));
        }
        total = total
            .checked_add(range.end - range.start)
            .filter(|&total| total <= limit)
            .ok_or_else(exceeded)?;
    }
    if !ranges.is_sorted_by(|a, b| a.end <= b.start) {
        return Err(bad_request(
            "ranges must be ascending and disjoint".to_string(),
        ));
    }
    Ok(ranges)
}
