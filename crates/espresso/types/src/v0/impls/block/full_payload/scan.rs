//! One pass over a payload's bytes as they arrive.

use std::ops::Range;

use committable::{Commitment, RawCommitmentBuilder};
use thiserror::Error;

use super::{MIN_PARALLEL_BYTES, MIN_PARALLEL_TRANSACTIONS};
use crate::{
    NUM_TXS_BYTE_LEN, NamespaceId, NsPayloadByteLen, NsTable, NsTableValidationError, NumTxs,
    NumTxsUnchecked, PayloadByteLen, TX_OFFSET_BYTE_LEN, Transaction, TxPayloadRange,
    TxTableEntries, v0::impls::block::usize_from_bytes,
};

/// What a payload's transaction count and index are read from, for the namespace table of its
/// block, without holding the payload.
///
/// Feed it the payload's bytes in order, in pieces of any size, then finish it. It counts the
/// transactions as [`Payload`](crate::Payload) counts them, whatever the namespace table. It also
/// indexes the payload: the commitment and byte range of each transaction, in block order, and each
/// namespace's byte length. It refuses to index a payload whose namespace table fails
/// [`NsTable::validate`], since those namespaces can overlap, and one whose transactions together
/// span more bytes than the payload has. Only overlapping transactions do that, and hashing them could take time that grows
/// with the square of the payload's size.
pub struct PayloadScan {
    byte_len: usize,

    /// How many bytes were fed so far.
    position: usize,

    counter: Counter,
    indexer: Result<Indexer, IndexRefusal>,
}

/// What [`PayloadScan`] read from a payload.
#[derive(Debug)]
pub struct ScannedPayload {
    /// The number of transactions, as [`Payload`](crate::Payload) counts them.
    pub num_transactions: usize,

    /// Each namespace, in the order of the namespace table, unless indexing was refused.
    pub index: Result<Vec<ScannedNamespace>, IndexRefusal>,
}

/// A namespace of a payload [`PayloadScan`] indexed.
#[derive(Debug, PartialEq, Eq)]
pub struct ScannedNamespace {
    pub id: NamespaceId,

    /// The bytes of the payload that the namespace table gives the namespace.
    pub byte_len: usize,

    /// The commitment of each transaction of the namespace, in order.
    pub transactions: Vec<Commitment<Transaction>>,

    /// Where each transaction's bytes are in the payload, in the same order.
    pub ranges: Vec<Range<usize>>,
}

/// Why [`PayloadScan`] did not index a payload.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum IndexRefusal {
    #[error("the namespace table is invalid: {0}")]
    NamespaceTable(NsTableValidationError),

    #[error("the transactions span more bytes than the payload has")]
    OverlappingTransactions,
}

/// A payload fed to [`PayloadScan`] that does not have the length it was scanned for.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScanError {
    #[error("the payload is longer than {0} bytes")]
    TooLong(usize),

    #[error("the payload ended after {got} of {expected} bytes")]
    TooShort { got: usize, expected: usize },
}

impl PayloadScan {
    /// A scan of a payload of `byte_len` bytes in a block with the namespace table `ns_table`.
    pub fn new(ns_table: &NsTable, byte_len: usize) -> Self {
        let payload_len = PayloadByteLen(byte_len);
        let namespaces: Vec<_> = ns_table
            .iter()
            .map(|index| {
                let id = ns_table.read_ns_id_unchecked(&index);
                (id, ns_table.ns_range(&index, &payload_len).as_block_range())
            })
            .collect();
        let counter = Counter::new(&namespaces);
        let indexer = match ns_table.validate(&payload_len) {
            Ok(()) => Ok(Indexer::new(namespaces, byte_len)),
            Err(err) => Err(IndexRefusal::NamespaceTable(err)),
        };
        Self {
            byte_len,
            position: 0,
            counter,
            indexer,
        }
    }

    /// Reads the next `bytes` of the payload.
    pub fn update(&mut self, bytes: &[u8]) -> Result<(), ScanError> {
        let end = self.position + bytes.len();
        if end > self.byte_len {
            return Err(ScanError::TooLong(self.byte_len));
        }
        self.counter.update(self.position, bytes);
        if let Ok(indexer) = &mut self.indexer
            && let Err(refusal) = indexer.update(self.position, bytes)
        {
            self.indexer = Err(refusal);
        }
        self.position = end;
        Ok(())
    }

    /// What the scan read, once it read the whole payload.
    pub fn finish(self) -> Result<ScannedPayload, ScanError> {
        if self.position < self.byte_len {
            return Err(ScanError::TooShort {
                got: self.position,
                expected: self.byte_len,
            });
        }
        Ok(ScannedPayload {
            num_transactions: self.counter.count,
            index: self.indexer.map(|indexer| indexer.done),
        })
    }
}

/// Counts the transactions from the first bytes of each namespace, wherever the namespace table
/// puts them.
struct Counter {
    /// The transaction counts still to read, latest first.
    unread: Vec<CountAt>,

    /// The transaction counts begun and not complete.
    reading: Vec<CountAt>,

    count: usize,
}

/// Where a namespace declares how many transactions it has.
struct CountAt {
    start: usize,
    read: Vec<u8>,
    ns_len: usize,
}

impl Counter {
    fn new(namespaces: &[(NamespaceId, Range<usize>)]) -> Self {
        // A namespace too short for a transaction table entry has no transactions.
        let min_len = NUM_TXS_BYTE_LEN + TX_OFFSET_BYTE_LEN;
        let mut unread: Vec<_> = namespaces
            .iter()
            .filter(|(_, range)| range.len() >= min_len)
            .map(|(_, range)| CountAt {
                start: range.start,
                read: Vec::with_capacity(NUM_TXS_BYTE_LEN),
                ns_len: range.len(),
            })
            .collect();
        unread.sort_by_key(|at| std::cmp::Reverse(at.start));
        Self {
            unread,
            reading: Vec::new(),
            count: 0,
        }
    }

    /// Reads `bytes`, which are at `position` of the payload.
    fn update(&mut self, position: usize, bytes: &[u8]) {
        let end = position + bytes.len();
        while let Some(at) = self.unread.pop_if(|at| at.start < end) {
            self.reading.push(at);
        }
        self.reading.retain_mut(|at| {
            let from = at.start + at.read.len();
            let to = (at.start + NUM_TXS_BYTE_LEN).min(end);
            at.read
                .extend_from_slice(&bytes[from - position..to - position]);
            if at.read.len() < NUM_TXS_BYTE_LEN {
                return true;
            }
            let declared = NumTxsUnchecked(usize_from_bytes::<NUM_TXS_BYTE_LEN>(&at.read));
            self.count += NumTxs::new(&declared, &NsPayloadByteLen(at.ns_len)).0;
            false
        });
    }
}

/// Indexes a payload whose namespace table is valid, so that its namespaces follow each other
/// from the payload's start to its end.
struct Indexer {
    /// The namespaces still to read, latest first.
    unread: Vec<(NamespaceId, Range<usize>)>,

    reading: Option<Namespace>,
    done: Vec<ScannedNamespace>,

    /// How many more bytes the transactions may span.
    budget: usize,
}

impl Indexer {
    fn new(mut namespaces: Vec<(NamespaceId, Range<usize>)>, byte_len: usize) -> Self {
        namespaces.reverse();
        Self {
            unread: namespaces,
            reading: None,
            done: Vec::new(),
            budget: byte_len,
        }
    }

    /// Reads `bytes`, which are at `position` of the payload.
    fn update(&mut self, mut position: usize, mut bytes: &[u8]) -> Result<(), IndexRefusal> {
        while !bytes.is_empty() {
            let namespace = match &mut self.reading {
                Some(namespace) => namespace,
                None => {
                    let (id, range) = self
                        .unread
                        .pop()
                        .expect("the namespaces of a valid table cover the payload");
                    self.reading.insert(Namespace::new(id, range))
                },
            };
            let len = bytes.len().min(namespace.range.end - position);
            let (these, rest) = bytes.split_at(len);
            namespace.update(position - namespace.range.start, these, &mut self.budget)?;
            position += len;
            bytes = rest;
            if position == namespace.range.end {
                let namespace = self.reading.take().expect("a namespace is being read");
                self.done.push(namespace.finish());
            }
        }
        Ok(())
    }
}

/// A namespace being indexed.
struct Namespace {
    id: NamespaceId,

    /// Where it is in the payload.
    range: Range<usize>,

    /// Its first bytes, as far as its transaction table reaches.
    table: Vec<u8>,

    /// Its transactions, once its table is read.
    transactions: Option<Transactions>,
}

impl Namespace {
    fn new(id: NamespaceId, range: Range<usize>) -> Self {
        Self {
            id,
            range,
            table: Vec::new(),
            transactions: None,
        }
    }

    /// Reads `bytes`, which are at `position` of the namespace, taking the bytes its transactions
    /// span from `budget`.
    fn update(
        &mut self,
        mut position: usize,
        mut bytes: &[u8],
        budget: &mut usize,
    ) -> Result<(), IndexRefusal> {
        if self.transactions.is_none() {
            let wanted = self.table_len().saturating_sub(self.table.len());
            let (table, rest) = bytes.split_at(wanted.min(bytes.len()));
            self.table.extend_from_slice(table);
            position += table.len();
            bytes = rest;
            // Once the number of transactions is read, the table reaches further.
            let wanted = self.table_len().saturating_sub(self.table.len());
            let (table, rest) = bytes.split_at(wanted.min(bytes.len()));
            self.table.extend_from_slice(table);
            position += table.len();
            bytes = rest;
            if self.table.len() == self.table_len() {
                self.transactions =
                    Some(Transactions::new(self.id, &self.table, self.len(), budget)?);
            }
        }
        if let Some(transactions) = &mut self.transactions {
            transactions.update(position, bytes);
        }
        Ok(())
    }

    /// How many of the namespace's first bytes hold its transaction table, as far as is known.
    ///
    /// Before the number of transactions is read, this is where that number ends.
    fn table_len(&self) -> usize {
        let header = NUM_TXS_BYTE_LEN.min(self.len());
        if self.table.len() < header {
            return header;
        }
        header + self.num_txs().0 * TX_OFFSET_BYTE_LEN
    }

    fn num_txs(&self) -> NumTxs {
        NumTxs::new(&self.declared(), &NsPayloadByteLen(self.len()))
    }

    fn declared(&self) -> NumTxsUnchecked {
        let header = NUM_TXS_BYTE_LEN.min(self.table.len());
        NumTxsUnchecked(usize_from_bytes::<NUM_TXS_BYTE_LEN>(&self.table[..header]))
    }

    fn len(&self) -> usize {
        self.range.len()
    }

    fn finish(self) -> ScannedNamespace {
        let (transactions, ranges) = self
            .transactions
            .expect("a namespace's table ends within it")
            .finish();
        let start = self.range.start;
        ScannedNamespace {
            id: self.id,
            byte_len: self.range.len(),
            transactions,
            ranges: ranges
                .into_iter()
                .map(|range| start + range.start..start + range.end)
                .collect(),
        }
    }
}

/// The transactions of a namespace whose table is read, hashed as their bytes arrive.
///
/// Transactions can overlap, so each is hashed on its own while its bytes pass. Those whose bytes
/// all come in one piece are hashed in parallel; those whose bytes span pieces are hashed as each
/// piece passes.
struct Transactions {
    id: NamespaceId,

    /// Where each transaction is in the namespace, by its position in the namespace.
    ranges: Vec<Range<usize>>,

    /// The positions of the transactions not begun, latest start first.
    unread: Vec<usize>,

    /// The transactions begun and not complete, with what is hashed of each.
    reading: Vec<(usize, Option<RawCommitmentBuilder<Transaction>>)>,

    commitments: Vec<Option<Commitment<Transaction>>>,
}

impl Transactions {
    /// The transactions the table `table` of a namespace `id` of `ns_len` bytes lists, taking the
    /// bytes they span from `budget`.
    fn new(
        id: NamespaceId,
        table: &[u8],
        ns_len: usize,
        budget: &mut usize,
    ) -> Result<Self, IndexRefusal> {
        let header = NUM_TXS_BYTE_LEN.min(ns_len);
        let declared = NumTxsUnchecked(usize_from_bytes::<NUM_TXS_BYTE_LEN>(&table[..header]));
        let (entries, _) = table[header..].as_chunks::<TX_OFFSET_BYTE_LEN>();
        let entries = entries
            .iter()
            .map(|entry| usize_from_bytes::<TX_OFFSET_BYTE_LEN>(entry));
        let mut prev = None;
        let mut ranges = Vec::new();
        for cur in entries {
            let range = TxPayloadRange::new(
                &declared,
                &TxTableEntries { cur, prev },
                &NsPayloadByteLen(ns_len),
            )
            .0;
            *budget = budget
                .checked_sub(range.len())
                .ok_or(IndexRefusal::OverlappingTransactions)?;
            ranges.push(range);
            prev = Some(cur);
        }
        let mut transactions = Self {
            id,
            commitments: vec![None; ranges.len()],
            unread: Vec::new(),
            reading: Vec::new(),
            ranges,
        };
        for position in 0..transactions.ranges.len() {
            if transactions.ranges[position].is_empty() {
                let builder = transactions.builder(position);
                transactions.commitments[position] = Some(builder.finalize());
            } else {
                transactions.unread.push(position);
            }
        }
        // Stable, so that equal starts keep their order; reversed, so that the earliest pops first.
        let ranges = &transactions.ranges;
        transactions
            .unread
            .sort_by_key(|&position| ranges[position].start);
        transactions.unread.reverse();
        Ok(transactions)
    }

    /// Hashes `bytes`, which are at `position` of the namespace, into the transactions they are
    /// part of.
    fn update(&mut self, position: usize, bytes: &[u8]) {
        let end = position + bytes.len();
        // A transaction not begun starts at or after `position`, so it lies within `bytes` if it
        // ends there.
        let mut within = Vec::new();
        while let Some(&next) = self.unread.last()
            && self.ranges[next].start < end
        {
            self.unread.pop();
            match self.ranges[next].end <= end {
                true => within.push(next),
                false => self.reading.push((next, Some(self.builder(next)))),
            }
        }
        let ranges = &self.ranges;
        let commitments = &mut self.commitments;
        self.reading.retain_mut(|(at, builder)| {
            let range = &ranges[*at];
            let from = range.start.max(position);
            let to = range.end.min(end);
            let hashed = absorb(
                builder
                    .take()
                    .expect("a transaction being read has a builder"),
                &bytes[from - position..to - position],
            );
            if range.end <= end {
                commitments[*at] = Some(hashed.finalize());
                return false;
            }
            *builder = Some(hashed);
            true
        });
        for (at, commitment) in self.commit_within(position, bytes, &within) {
            self.commitments[at] = Some(commitment);
        }
    }

    /// The commitment of each transaction at the positions `within`, whose bytes all lie in
    /// `bytes`, which are at `position` of the namespace.
    ///
    /// Many transactions, or many bytes, are hashed in parallel.
    fn commit_within(
        &self,
        position: usize,
        bytes: &[u8],
        within: &[usize],
    ) -> Vec<(usize, Commitment<Transaction>)> {
        use p3_maybe_rayon::prelude::*;

        let commit = |&at: &usize| {
            let range = &self.ranges[at];
            let tx = &bytes[range.start - position..range.end - position];
            (at, absorb(self.builder(at), tx).finalize())
        };
        if within.len() < MIN_PARALLEL_TRANSACTIONS && bytes.len() < MIN_PARALLEL_BYTES {
            return within.iter().map(commit).collect();
        }
        within.par_iter().map(commit).collect()
    }

    /// The commitment of a transaction at `position`, with none of its bytes hashed yet.
    ///
    /// It hashes as [`Transaction`]'s commitment does, which hashes its bytes after their length.
    fn builder(&self, position: usize) -> RawCommitmentBuilder<Transaction> {
        RawCommitmentBuilder::new("Transaction")
            .u64_field("namespace", self.id.0)
            .u64(self.ranges[position].len() as u64)
    }

    /// Each transaction's commitment, and where it is in the namespace.
    fn finish(self) -> (Vec<Commitment<Transaction>>, Vec<Range<usize>>) {
        let commitments = self
            .commitments
            .into_iter()
            .map(|commitment| commitment.expect("every transaction ends within its namespace"))
            .collect();
        (commitments, self.ranges)
    }
}

/// `builder` with `bytes` hashed into it.
///
/// The builder takes bytes in arrays of a fixed size, so `bytes` goes in as arrays of falling
/// sizes.
fn absorb(
    mut builder: RawCommitmentBuilder<Transaction>,
    mut bytes: &[u8],
) -> RawCommitmentBuilder<Transaction> {
    macro_rules! arrays_of {
        ($($size:literal),*) => {$(
            while let Some((array, rest)) = bytes.split_first_chunk::<$size>() {
                builder = builder.fixed_size_bytes(array);
                bytes = rest;
            }
        )*};
    }
    arrays_of!(4096, 512, 64, 8, 1);
    builder
}

#[cfg(test)]
mod tests {
    use committable::Committable;
    use hotshot_query_service_types::availability::QueryablePayload;
    use hotshot_types::traits::{BlockPayload, EncodeBytes};
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha20Rng;

    use super::*;
    use crate::{NsTableBuilder, Payload, SeqTypes, v0_3::ChainConfig};

    /// What `Payload` reads from a payload, to check a scan against.
    struct Expected {
        num_transactions: usize,

        /// Each namespace's id, byte length and transaction commitments, with the transactions'
        /// bytes in place of their ranges.
        namespaces: Vec<(ScannedNamespace, Vec<Vec<u8>>)>,

        /// The bytes the transactions span together, more than the payload has if they overlap.
        spanned: usize,
    }

    /// What `Payload` reads from `bytes` with `ns_table`.
    fn expected(bytes: &[u8], ns_table: &NsTable) -> Expected {
        let payload = Payload::from_bytes(bytes, ns_table);
        let byte_len = payload.byte_len();
        let mut namespaces: Vec<(ScannedNamespace, Vec<Vec<u8>>)> = ns_table
            .iter()
            .map(|index| {
                let namespace = ScannedNamespace {
                    id: ns_table.read_ns_id_unchecked(&index),
                    byte_len: ns_table.ns_range(&index, &byte_len).as_block_range().len(),
                    transactions: Vec::new(),
                    ranges: Vec::new(),
                };
                (namespace, Vec::new())
            })
            .collect();
        let mut spanned = 0;
        for (index, transaction) in QueryablePayload::<SeqTypes>::enumerate(&payload, ns_table) {
            spanned += transaction.payload().len();
            let (namespace, payloads) = &mut namespaces[index.ns_index.0];
            namespace.transactions.push(transaction.commit());
            payloads.push(transaction.payload().to_vec());
        }
        Expected {
            num_transactions: payload.num_transactions(ns_table),
            namespaces,
            spanned,
        }
    }

    /// Scans `bytes` fed in random pieces.
    fn scan(bytes: &[u8], ns_table: &NsTable, rng: &mut ChaCha20Rng) -> ScannedPayload {
        let mut scan = PayloadScan::new(ns_table, bytes.len());
        let mut rest = bytes;
        while !rest.is_empty() {
            let len = rng.gen_range(1..=rest.len().min(64));
            let (piece, after) = rest.split_at(len);
            scan.update(piece).unwrap();
            rest = after;
        }
        scan.finish().unwrap()
    }

    /// Checks the scan of `bytes` against `Payload`.
    fn check(bytes: &[u8], ns_table: &NsTable, rng: &mut ChaCha20Rng) {
        let Expected {
            num_transactions,
            namespaces,
            spanned,
        } = expected(bytes, ns_table);
        let scanned = scan(bytes, ns_table, rng);
        // At once, every transaction is hashed apart from the others, in parallel if many.
        let mut whole = PayloadScan::new(ns_table, bytes.len());
        whole.update(bytes).unwrap();
        let whole = whole.finish().unwrap();
        assert_eq!(whole.num_transactions, scanned.num_transactions);
        assert_eq!(whole.index, scanned.index);
        assert_eq!(scanned.num_transactions, num_transactions);
        match ns_table.validate(&PayloadByteLen(bytes.len())) {
            Err(err) => assert_eq!(scanned.index, Err(IndexRefusal::NamespaceTable(err))),
            Ok(()) if spanned > bytes.len() => {
                assert_eq!(scanned.index, Err(IndexRefusal::OverlappingTransactions))
            },
            Ok(()) => {
                let scanned = scanned.index.unwrap();
                assert_eq!(scanned.len(), namespaces.len());
                for (mut scanned, (namespace, payloads)) in scanned.into_iter().zip(namespaces) {
                    let found: Vec<_> = scanned
                        .ranges
                        .drain(..)
                        .map(|range| bytes[range].to_vec())
                        .collect();
                    assert_eq!(found, payloads);
                    assert_eq!(scanned, namespace);
                }
            },
        }
    }

    /// A valid namespace table for namespaces of the lengths `lens`.
    fn ns_table_of(lens: &[usize]) -> NsTable {
        let mut builder = NsTableBuilder::new();
        let mut offset = 0;
        for (id, len) in lens.iter().enumerate() {
            offset += len;
            builder.append_entry(NamespaceId(id as u64 + 1), offset);
        }
        builder.into_ns_table()
    }

    /// A namespace whose transaction table lists `offsets`, which need not increase, followed by
    /// `body_len` random bytes.
    fn namespace_with(offsets: &[u32], body_len: usize, rng: &mut ChaCha20Rng) -> Vec<u8> {
        let mut bytes = (offsets.len() as u32).to_le_bytes().to_vec();
        for offset in offsets {
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        bytes.extend((0..body_len).map(|_| rng.r#gen::<u8>()));
        bytes
    }

    #[test]
    fn a_built_payload_scans_as_it_reads() {
        let mut rng = ChaCha20Rng::seed_from_u64(1);
        for _ in 0..50 {
            let transactions: Vec<_> = (0..rng.gen_range(0..120))
                .map(|_| {
                    let namespace = NamespaceId(rng.gen_range(0..4));
                    let len = rng.gen_range(0..300);
                    Transaction::new(namespace, (0..len).map(|_| rng.r#gen()).collect())
                })
                .collect();
            let (payload, ns_table) =
                Payload::from_transactions_sync(&transactions, ChainConfig::default()).unwrap();
            let bytes = payload.encode();
            check(&bytes, &ns_table, &mut rng);
            let scanned = scan(&bytes, &ns_table, &mut rng);
            let commitments: Vec<_> = scanned
                .index
                .unwrap()
                .into_iter()
                .flat_map(|namespace| namespace.transactions)
                .collect();
            assert_eq!(commitments.len(), transactions.len());
        }
    }

    #[test]
    fn transaction_tables_that_do_not_increase_scan_as_they_read() {
        let mut rng = ChaCha20Rng::seed_from_u64(2);
        for _ in 0..500 {
            let namespaces: Vec<Vec<u8>> = (0..rng.gen_range(1..4))
                .map(|_| {
                    let body_len = rng.gen_range(0..40);
                    let mut offsets: Vec<u32> = (0..rng.gen_range(0..6))
                        .map(|_| rng.gen_range(0..=body_len as u32 + 4))
                        .collect();
                    if rng.gen_bool(0.3) {
                        offsets.sort();
                    }
                    namespace_with(&offsets, body_len, &mut rng)
                })
                .collect();
            let lens: Vec<_> = namespaces.iter().map(Vec::len).collect();
            check(&namespaces.concat(), &ns_table_of(&lens), &mut rng);
        }
    }

    #[test]
    fn transaction_tables_cut_short_scan_as_they_read() {
        let mut rng = ChaCha20Rng::seed_from_u64(3);
        for _ in 0..300 {
            // Declared counts and offsets beyond the namespace, and namespaces shorter than a
            // table entry.
            let len = rng.gen_range(1..24);
            let mut bytes: Vec<u8> = (0..len).map(|_| rng.r#gen()).collect();
            if rng.gen_bool(0.5) && len >= 4 {
                bytes[..4].copy_from_slice(&rng.gen_range(0u32..8).to_le_bytes());
            }
            check(&bytes, &ns_table_of(&[len]), &mut rng);
        }
    }

    #[test]
    fn invalid_namespace_tables_are_counted_and_not_indexed() {
        let mut rng = ChaCha20Rng::seed_from_u64(4);
        for _ in 0..300 {
            let len = rng.gen_range(0..64);
            let bytes: Vec<u8> = (0..len).map(|_| rng.gen_range(0..3)).collect();
            let entries = rng.gen_range(0..5);
            let mut table = (entries as u32).to_le_bytes().to_vec();
            for _ in 0..entries {
                table.extend_from_slice(&rng.gen_range(0u32..3).to_le_bytes());
                table.extend_from_slice(&rng.gen_range(0u32..72).to_le_bytes());
            }
            check(&bytes, &NsTable::from_bytes_unchecked(&table), &mut rng);
        }
    }

    /// Transactions that overlap many times over are refused before any of them is hashed.
    #[test]
    fn transactions_spanning_the_payload_again_and_again_are_refused() {
        let body_len = 1000;
        let offsets: Vec<u32> = (0..100)
            .map(|n| if n % 2 == 0 { 0 } else { body_len })
            .collect();
        let bytes = namespace_with(
            &offsets,
            body_len as usize,
            &mut ChaCha20Rng::seed_from_u64(5),
        );
        let ns_table = ns_table_of(&[bytes.len()]);
        let mut scan = PayloadScan::new(&ns_table, bytes.len());
        scan.update(&bytes).unwrap();
        let scanned = scan.finish().unwrap();
        assert_eq!(scanned.num_transactions, 100);
        assert_eq!(scanned.index, Err(IndexRefusal::OverlappingTransactions));
    }

    #[test]
    fn a_payload_of_another_length_is_an_error() {
        let ns_table = ns_table_of(&[8]);
        let mut scan = PayloadScan::new(&ns_table, 8);
        assert_eq!(scan.update(&[0; 9]), Err(ScanError::TooLong(8)));
        scan.update(&[0; 5]).unwrap();
        let short = scan.finish().unwrap_err();
        assert_eq!(
            short,
            ScanError::TooShort {
                got: 5,
                expected: 8
            }
        );
    }
}
