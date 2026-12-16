//! What the SQL backends share: how they lay out keys and values in their tables.

use anyhow::Context;
use espresso_types::v0_3::EventKey;
use hotshot_types::data::EpochNumber;

use crate::store::Part;

/// The key of how far the events go in `membership_meta`.
pub(crate) const EVENTS_UNTIL: &str = "events_until";

/// The key of the checkpoint's epoch in `membership_meta`.
pub(crate) const CHECKPOINT_EPOCH: &str = "checkpoint_epoch";

/// The key of the checkpoint in `membership_meta`.
pub(crate) const CHECKPOINT: &str = "checkpoint";

/// The number that stands for `part` in `membership_epochs`. Stored: never change one.
pub(crate) fn code(part: Part) -> i16 {
    match part {
        Part::Stake => 0,
        Part::Validators => 1,
        Part::DrbResult => 2,
        Part::DrbInput => 3,
        Part::Root => 4,
    }
}

/// The latest epoch before `before` as a 64-bit integer, the latest of all without `before`; none
/// before epoch 0. Every stored epoch fits a 64-bit integer, so a later one stands for all.
pub(crate) fn last_before(before: Option<EpochNumber>) -> Option<i64> {
    match before {
        None => Some(i64::MAX),
        Some(epoch) => epoch
            .u64()
            .checked_sub(1)
            .map(|last| i64::try_from(last).unwrap_or(i64::MAX)),
    }
}

/// The first event key that can be stored, as 64-bit integers, at or after `from`; none if no
/// stored key comes at or after it.
pub(crate) fn start(from: EventKey) -> Option<(i64, i64)> {
    let block = i64::try_from(from.0).ok()?;
    match i64::try_from(from.1) {
        Ok(index) => Some((block, index)),
        Err(_) => Some((block.checked_add(1)?, 0)),
    }
}

/// `n` as a 64-bit integer, as the tables store it.
pub(crate) fn int(n: u64) -> anyhow::Result<i64> {
    i64::try_from(n).with_context(|| format!("{n} does not fit a 64-bit integer"))
}

/// A 64-bit integer this crate wrote from a `u64`.
pub(crate) fn uint(n: i64) -> anyhow::Result<u64> {
    u64::try_from(n).with_context(|| format!("negative value {n} in a membership table"))
}
