//! What the SQL backends of the chain share: how they lay out keys and values in their tables.

use std::cmp::Ordering;

use anyhow::Context;
use committable::Commitment;
use espresso_types::NamespaceId;
use hotshot_types::data::BlockNumber;
use store_api::{
    HeightTotals, Part, Totals, TransactionLocation, TransactionPlace, TransactionRank,
};

use super::backend::Read;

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

/// A row of a range read: a height, its item, and one of its parts if it has any of those asked
/// for.
pub(crate) type ReadRow = (i64, Vec<u8>, Option<i16>, Option<Vec<u8>>);

/// The reads of `rows`, which come in height order, of the parts `asked`.
pub(crate) fn reads_of(rows: Vec<ReadRow>, asked: &[Part]) -> anyhow::Result<Vec<Read>> {
    let mut reads: Vec<Read> = Vec::new();
    for (height, item, part, data) in rows {
        let height = block(height)?;
        if reads.last().is_none_or(|read| read.height != height) {
            reads.push(Read {
                height,
                item: item.into(),
                parts: Vec::new(),
            });
        }
        let Some(stored) = part else {
            continue;
        };
        let part = asked
            .iter()
            .copied()
            .find(|part| id(*part) == stored)
            .context("a part that was not asked for")?;
        let read = reads.last_mut().expect("pushed above");
        read.parts.push((part, data.unwrap_or_default().into()));
    }
    for read in &mut reads {
        read.parts.sort_by_key(|(part, _)| *part);
    }
    Ok(reads)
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

/// The location columns of a `chain_transactions` row: namespace, index in the namespace, first
/// byte and the byte after the last.
pub(crate) type LocationColumns = (i64, i64, i64, i64);

/// A `chain_transactions` row as the lookups select it: hash, height, position, and the location
/// columns.
pub(crate) type PlaceRow = (Vec<u8>, i64, i64, i64, i64, i64, i64);

/// The location columns of a transaction at `location`.
pub(crate) fn location_columns(location: &TransactionLocation) -> anyhow::Result<LocationColumns> {
    Ok((
        int(location.namespace.0)?,
        int(location.index_in_namespace)?,
        int(location.range.start)?,
        int(location.range.end)?,
    ))
}

/// The place of the transaction of `row`.
pub(crate) fn place_of(row: PlaceRow) -> anyhow::Result<TransactionPlace> {
    let (hash, height, position, namespace, index_in_namespace, start, end) = row;
    let hash = <[u8; 32]>::try_from(hash.as_slice()).context("a transaction hash of a bad size")?;
    Ok(TransactionPlace {
        hash: Commitment::from_raw(hash),
        height: block(height)?,
        position: uint(position)?,
        location: TransactionLocation {
            namespace: NamespaceId(uint(namespace)?),
            index_in_namespace: uint(index_in_namespace)?,
            range: uint(start)?..uint(end)?,
        },
    })
}

/// The bounds on height and index in the namespace of the transactions of `namespace` ranked at
/// or before `at`; `None` if none is.
pub(crate) fn namespace_bound(at: TransactionRank, namespace: NamespaceId) -> Option<(i64, i64)> {
    let height = *at.height;
    let (height, index) = match at.namespace.cmp(&namespace) {
        Ordering::Greater => (height, u64::MAX),
        Ordering::Equal => (height, at.index_in_namespace),
        Ordering::Less => (height.checked_sub(1)?, u64::MAX),
    };
    Some((clamped(height), clamped(index)))
}

/// The totals of one height from its `chain_totals` rows of namespace, transactions, bytes and
/// whether the payload was refused; `None` without rows.
pub(crate) fn height_totals_of(
    rows: impl IntoIterator<Item = (i64, i64, i64, bool)>,
) -> anyhow::Result<Option<HeightTotals>> {
    let mut found = None;
    for (namespace, transactions, bytes, refused) in rows {
        let height = found.get_or_insert_with(HeightTotals::default);
        if namespace == ALL_NAMESPACES {
            height.refused = refused;
            continue;
        }
        let totals = Totals {
            transactions: uint(transactions)?,
            bytes: uint(bytes)?,
        };
        height
            .namespaces
            .push((NamespaceId(uint(namespace)?), totals));
    }
    Ok(found)
}
