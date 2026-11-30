//! A storage instance: serves the chain store to the API instances through `store_api`'s store
//! service, and takes its share of the decide log from the deployment's consensus node into the
//! store.

pub mod ingest;

use std::time::Duration;

use chain_store::ChainStore;
use jiff::{Span, SpanRelativeTo};
use tokio::time::sleep;

/// How often the store prunes.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// The fewest heights a store keeps, however old. The API services over it resume from snapshots
/// of the chain's state some heights back, and consensus nodes catch up from its recent heights;
/// both need the heights to still be there, also after the chain or the store stood still.
pub const MIN_KEEP_HEIGHTS: u64 = 1024;

/// Forgets the heights and payloads older than `retention` every [`PRUNE_INTERVAL`]; see
/// [`ChainStore::prune`].
pub async fn prune(store: ChainStore, retention: Duration) {
    loop {
        match store.prune(retention, MIN_KEEP_HEIGHTS).await {
            Ok(0) => {},
            Ok(expired) => tracing::info!(expired, "deleted expired payloads"),
            Err(err) => tracing::warn!("pruning failed: {err:#}"),
        }
        sleep(PRUNE_INTERVAL).await;
    }
}

/// A retention period such as `30d`, `12h` or `1w 2d`, as [`jiff::Span`] reads it, with days of
/// 24 hours.
pub fn parse_retention(s: &str) -> anyhow::Result<Duration> {
    let span: Span = s.parse()?;
    let duration = span.to_duration(SpanRelativeTo::days_are_24_hours())?;
    anyhow::ensure!(
        duration.is_positive(),
        "a retention period must be positive"
    );
    Ok(duration.try_into()?)
}
