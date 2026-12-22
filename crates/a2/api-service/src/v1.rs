//! The v1 API, for clients of main's API, answered from the store as main's API answers it.
//!
//! The modules render through `espresso-api`'s v1 routers, which give the paths, formats and
//! errors of main's API. What the store does not keep, or what is not served yet, is answered with
//! 501. The answers come from the same reads as the v2 services, so they differ from main's where
//! the v2 services do: the store's heights, its floor and its newest height, as seen by this API
//! service.

use std::{ops::Range, sync::Arc};

use axum::Router;
use espresso_api::error::AvailabilityError;
use espresso_types::{ChainConfig, Header};
use futures::stream::{BoxStream, StreamExt};
use tonic::{Code, Status};

use crate::{ApiService, reader::Wait};

mod availability;
mod block_state;
mod database;
mod explorer;
mod fee_state;
mod l1;
mod light_client;
mod node;
mod reward_state;
mod status;
mod submit;
mod token;

pub(crate) use l1::L1;
pub(crate) use reward_state::RewardTrees;

/// The v1 routes, over `service`.
pub(crate) fn router(service: Arc<ApiService>) -> Router {
    let v1 = Arc::new(V1(service));
    Router::new()
        .merge(espresso_api::router_availability_v1(v1.clone()))
        .merge(espresso_api::router_block_state_v1(v1.clone()))
        .merge(espresso_api::router_database_v1(v1.clone()))
        .merge(espresso_api::router_explorer_v1(v1.clone()))
        .merge(espresso_api::router_fee_state_v1(v1.clone()))
        .merge(espresso_api::router_light_client_v1(v1.clone()))
        .merge(espresso_api::router_node_v1(v1.clone()))
        .merge(espresso_api::router_reward_v1(v1.clone()))
        .merge(espresso_api::router_status_v1(v1.clone()))
        .merge(espresso_api::router_submit_v1(v1.clone()))
        .merge(espresso_api::router_token_v1(v1))
}

/// The v1 API over the API service.
struct V1(Arc<ApiService>);

impl V1 {
    /// The header of the newest stored block and the chain config it names, if a block is
    /// stored.
    async fn newest_header(&self) -> anyhow::Result<Option<(Header, ChainConfig)>> {
        let Some(newest) = self.0.reader.newest().await.map_err(error)? else {
            return Ok(None);
        };
        let item = self.0.reader.item(newest, Wait::Briefly).await;
        let header = item.map_err(error)?.proposal.block_header().clone();
        let resolvable = header.chain_config();
        let config = match resolvable.resolve() {
            Some(config) => config,
            None => {
                let commitment = resolvable.commit();
                let stored = self.0.reader.store().chain_config(commitment).await?;
                stored.ok_or_else(|| anyhow::anyhow!("no chain config {commitment}"))?
            },
        };
        Ok(Some((header, config)))
    }
}

/// The v1 error of a failed read, whose kind `espresso-api` turns into the status main's API
/// answers.
fn error(status: Status) -> anyhow::Error {
    let message = status.message().to_string();
    match status.code() {
        Code::NotFound => AvailabilityError::NotFound(message).into(),
        Code::InvalidArgument => AvailabilityError::BadRequest(message).into(),
        Code::Unavailable => AvailabilityError::Unavailable(message).into(),
        Code::Unimplemented => AvailabilityError::NotImplemented(message).into(),
        _ => anyhow::anyhow!(message),
    }
}

/// The error of what this API service does not serve.
fn not_served(what: &str) -> anyhow::Error {
    AvailabilityError::NotImplemented(format!("an a2 API service does not serve {what}")).into()
}

/// Refuses `from..until` if it holds more than `limit` heights, as main's API does.
fn enforce_range(from: usize, until: usize, limit: u64) -> anyhow::Result<Range<u64>> {
    if until.saturating_sub(from) as u64 > limit {
        return Err(AvailabilityError::RangeExceeded(format!(
            "range {from}..{until} exceeds limit {limit}"
        ))
        .into());
    }
    Ok(from as u64..until as u64)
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

/// The values of `stream` until its first error, which v1 cannot send: a v1 stream carries no
/// errors, so it ends instead.
fn until_error<T: Send + 'static>(
    stream: BoxStream<'static, Result<T, Status>>,
) -> BoxStream<'static, T> {
    stream
        .inspect(|value| {
            if let Err(status) = value {
                tracing::debug!("a v1 stream ends: {status}");
            }
        })
        .take_while(|value| futures::future::ready(value.is_ok()))
        .filter_map(|value| futures::future::ready(value.ok()))
        .boxed()
}

#[cfg(test)]
mod tests;
