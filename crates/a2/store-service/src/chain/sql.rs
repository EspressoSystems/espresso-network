//! What the SQL backends of the chain share: how they lay out keys and values in their tables.

use anyhow::Context;
use hotshot_types::data::BlockNumber;
use store_api::Part;

/// How many heights one transaction of an advance walks at most.
pub(crate) const ADVANCE_STEPS: i64 = 10_000;

/// How many rows of a table one transaction of a prune deletes.
pub(crate) const PRUNE_BATCH: i64 = 10_000;

/// The `chain_totals` namespace of a payload's totals across all its namespaces.
pub(crate) const ALL_NAMESPACES: i64 = -1;

/// The `chain_complete` kind of items; the kind of a part is its [`id`].
pub(crate) const ITEMS: i16 = -1;

/// The number that stands for `part` in `chain_parts`.
///
/// These numbers are stored: never change one.
pub(crate) fn id(part: Part) -> i16 {
    match part {
        Part::VidCommon => 0,
        Part::Cert2 => 1,
        Part::StateCert => 2,
        Part::CertsKnown => 3,
        Part::PayloadInfo => 4,
        Part::Index => 5,
        Part::PayloadStored => 6,
        Part::State => 7,
    }
}

/// `n` as a 64-bit integer, for a value to store.
pub(crate) fn int(n: u64) -> anyhow::Result<i64> {
    i64::try_from(n).with_context(|| format!("{n} does not fit a 64-bit integer"))
}

/// `n` as a 64-bit integer bound of a query.
///
/// Every stored value fits a 64-bit integer, so a larger bound stands for one past them all.
pub(crate) fn clamped(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// A 64-bit integer this crate wrote from a `u64`.
pub(crate) fn uint(n: i64) -> anyhow::Result<u64> {
    u64::try_from(n).with_context(|| format!("negative value {n} in a chain table"))
}

/// A 64-bit integer this crate wrote from a height.
pub(crate) fn block(n: i64) -> anyhow::Result<BlockNumber> {
    uint(n).map(BlockNumber::new)
}
