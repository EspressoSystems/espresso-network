//! The newest payloads a store wrote, kept in memory for readers in the same process.
//!
//! A process that both writes payloads and serves them, as a validator node does, reads each
//! payload back for its clients soon after writing it. Keeping the newest payloads here, as the
//! buffers they were written from, spares those reads, and the wait until a staged payload is
//! uploaded. A payload larger than the whole cache is not kept.

use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::{Mutex, PoisonError},
};

use bytes::Bytes;
use hotshot_types::data::VidCommitment;

/// The newest payloads by commitment, up to a total size.
#[derive(Debug)]
pub(crate) struct RecentPayloads {
    limit: u64,
    inner: Mutex<Inner>,
}

/// What a cache holds, under its lock.
#[derive(Debug, Default)]
struct Inner {
    /// The bytes of all payloads kept.
    bytes: u64,

    /// Each payload as the chunks it was written in.
    by_commitment: HashMap<VidCommitment, Vec<Bytes>>,

    /// The commitments in the order their payloads were kept, oldest first.
    order: VecDeque<VidCommitment>,
}

impl RecentPayloads {
    /// A cache of at most `limit` bytes of payloads.
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            inner: Mutex::default(),
        }
    }

    /// The bytes a cache holds at most.
    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    /// Keeps the payload `commitment`, written as `chunks`, forgetting the oldest payloads as
    /// needed.
    pub(crate) fn insert(&self, commitment: VidCommitment, chunks: Vec<Bytes>) {
        let size: u64 = chunks.iter().map(|chunk| chunk.len() as u64).sum();
        if size > self.limit {
            return;
        }
        // Nothing panics while holding the lock.
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.by_commitment.contains_key(&commitment) {
            return;
        }
        inner.bytes += size;
        inner.by_commitment.insert(commitment, chunks);
        inner.order.push_back(commitment);
        while inner.bytes > self.limit {
            let oldest = inner
                .order
                .pop_front()
                .expect("kept payloads have commitments");
            let forgotten = inner
                .by_commitment
                .remove(&oldest)
                .expect("kept commitments have payloads");
            inner.bytes -= forgotten
                .iter()
                .map(|chunk| chunk.len() as u64)
                .sum::<u64>();
        }
    }

    /// The bytes in `range` of the payload `commitment`, if kept, as slices of the buffers it was
    /// written from. `range` lies within the payload.
    pub(crate) fn get(&self, commitment: &VidCommitment, range: Range<u64>) -> Option<Vec<Bytes>> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let chunks = inner.by_commitment.get(commitment)?;
        let mut slices = Vec::new();
        let mut start = 0;
        for chunk in chunks {
            let end = start + chunk.len() as u64;
            let from = range.start.clamp(start, end);
            let to = range.end.clamp(start, end);
            if from < to {
                slices.push(chunk.slice((from - start) as usize..(to - start) as usize));
            }
            start = end;
        }
        Some(slices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::conformance::payload_commitment as commitment;

    /// The oldest payloads go once the total passes the limit; one larger than the limit is never
    /// kept.
    #[test]
    fn keeps_the_newest_payloads_up_to_the_limit() {
        let cache = RecentPayloads::new(10);
        let chunk = |bytes: &'static [u8]| vec![Bytes::from_static(bytes)];
        cache.insert(commitment(1), chunk(b"aaaa"));
        cache.insert(commitment(2), chunk(b"bbbb"));
        cache.insert(commitment(3), chunk(b"cccc"));
        assert_eq!(cache.get(&commitment(1), 0..4), None);
        assert_eq!(cache.get(&commitment(2), 0..4), Some(chunk(b"bbbb")));
        assert_eq!(cache.get(&commitment(3), 0..4), Some(chunk(b"cccc")));

        cache.insert(commitment(4), chunk(b"ddddddddddd"));
        assert_eq!(cache.get(&commitment(4), 0..11), None);
        assert!(cache.get(&commitment(3), 0..4).is_some());
    }

    /// A range is cut from the chunks it spans, sharing their buffers.
    #[test]
    fn cuts_a_range_across_chunks() {
        let cache = RecentPayloads::new(100);
        let chunks = vec![Bytes::from_static(b"abc"), Bytes::from_static(b"defg")];
        cache.insert(commitment(1), chunks.clone());
        let slices = cache.get(&commitment(1), 1..5).unwrap();
        assert_eq!(slices, [&b"bc"[..], &b"de"[..]]);
        assert_eq!(slices[0].as_ptr(), chunks[0][1..].as_ptr());
        assert_eq!(cache.get(&commitment(1), 3..3), Some(Vec::new()));
    }
}
