//! The v1 status routes.
//!
//! The height, success rate and time since the last decide are served, of the newest stored block.
//! The keys and the metrics are not: they belong to the deployment's consensus node, and each
//! process of a deployment keeps metrics of its own.

use std::time::{SystemTime, UNIX_EPOCH};

use espresso_api::v1::{StatusApi, status::NodePublicKeys};
use hotshot_types::traits::block_contents::BlockHeader;

use super::{V1, error, not_served};
use crate::reader::Wait;

#[tonic::async_trait]
impl StatusApi for V1 {
    /// The number of heights up to and including the newest stored.
    async fn block_height(&self) -> anyhow::Result<u64> {
        let newest = self.0.reader.newest().await.map_err(error)?;
        Ok(newest.map_or(0, |height| height + 1))
    }

    /// The newest stored block's height over its view; not a number before any block, as main's
    /// before its first decide.
    async fn success_rate(&self) -> anyhow::Result<f64> {
        let reader = &self.0.reader;
        let Some(newest) = reader.newest().await.map_err(error)? else {
            return Ok(f64::NAN);
        };
        let item = reader.item(newest, Wait::Briefly).await.map_err(error)?;
        Ok((newest + 1) as f64 / item.proposal.view_number().u64() as f64)
    }

    /// Seconds since the newest stored block was made, by its header's timestamp, or since the
    /// Unix epoch before any block, as main's answers before its first decide.
    async fn time_since_last_decide(&self) -> anyhow::Result<u64> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let reader = &self.0.reader;
        let Some(newest) = reader.newest().await.map_err(error)? else {
            return Ok(now);
        };
        let item = reader.item(newest, Wait::Briefly).await.map_err(error)?;
        Ok(now.saturating_sub(item.proposal.block_header().timestamp()))
    }

    async fn metrics(&self) -> anyhow::Result<String> {
        Err(not_served("a node's metrics"))
    }

    async fn keys(&self) -> anyhow::Result<NodePublicKeys> {
        Err(not_served("the keys of its deployment's validator"))
    }
}
