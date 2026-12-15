use std::{collections::BTreeMap, iter, sync::Arc};

use async_trait::async_trait;
use committable::{Commitment, Committable};
use hotshot_query_service_types::availability::{QueryablePayload, VidCommonQueryData};
use hotshot_types::{
    data::ViewNumber,
    traits::{BlockPayload, EncodeBytes},
    utils::BuilderCommitment,
    vid::advz::{ADVZCommon, ADVZScheme},
};
use jf_advz::VidScheme;
use sha2::Digest;
use thiserror::Error;

use crate::{
    Index, Iter, NamespaceId, NsIndex, NsPayload, NsPayloadBuilder, NsPayloadRange, NsTable,
    NsTableBuilder, Payload, PayloadByteLen, SeqTypes, Transaction, TxIndex, TxProof,
    v0::impls::{NodeState, ValidatedState},
    v0_3::ChainConfig,
};

#[derive(serde::Deserialize, serde::Serialize, Error, Debug, Eq, PartialEq)]
pub enum BlockBuildingError {
    #[error("Parent state commitment {0} of block doesn't match current state commitment")]
    IncorrectParent(String),
    #[error("New view number ({new:?}) isn't strictly after current view ({curr:?})")]
    IncorrectView { new: ViewNumber, curr: ViewNumber },
    #[error("Genesis block either has zero or more than one transaction")]
    GenesisWrongSize,
    #[error("Genesis transaction not present in genesis block")]
    MissingGenesis,
    #[error("Genesis transaction in non-genesis block")]
    UnexpectedGenesis,
    #[error("ChainConfig is not available")]
    MissingChainConfig(String),
    #[error("Namespace payload needs {expected} bytes, buffer has {actual}")]
    NsPayloadBufferTooShort { expected: usize, actual: usize },
}

/// Proposer-side limit that keeps VID dispersal size bounded. Not a
/// validation rule.
pub(crate) const MAX_NAMESPACES_PER_BLOCK: usize = 50;

impl Payload {
    pub fn ns_table(&self) -> &NsTable {
        &self.ns_table
    }

    /// The bytes [`BlockPayload::encode`] returns, without the `Arc` handle.
    pub fn raw_payload(&self) -> &[u8] {
        &self.raw_payload
    }

    /// Read a transaction from this payload.
    pub fn transaction(&self, index: &Index) -> Option<Transaction> {
        let ns = &index.ns_index;
        let ns_id = self.ns_table.read_ns_id(ns)?;
        let ns_payload = self.ns_payload(ns);
        ns_payload.export_tx(&ns_id, &TxIndex(index.position as usize))
    }

    // CRATE-VISIBLE HELPERS START HERE

    pub(crate) fn read_ns_payload(&self, range: &NsPayloadRange) -> &NsPayload {
        NsPayload::from_bytes_slice(&self.raw_payload[range.as_block_range()])
    }

    /// Convenience wrapper for [`Self::read_ns_payload`].
    ///
    /// `index` is not checked. Use `self.ns_table().in_bounds()` as needed.
    pub(crate) fn ns_payload(&self, index: &NsIndex) -> &NsPayload {
        let ns_payload_range = self.ns_table().ns_range(index, &self.byte_len());
        self.read_ns_payload(&ns_payload_range)
    }

    pub fn byte_len(&self) -> PayloadByteLen {
        PayloadByteLen(self.raw_payload.len())
    }

    // PRIVATE HELPERS START HERE

    /// Need a sync version of [`BlockPayload::from_transactions`] in order to impl [`BlockPayload::empty`].
    pub fn from_transactions_sync(
        transactions: &[Transaction],
        chain_config: ChainConfig,
    ) -> Result<
        (Self, <Self as BlockPayload<SeqTypes>>::Metadata),
        <Self as BlockPayload<SeqTypes>>::Error,
    > {
        let _span = tracing::debug_span!("from_transactions").entered();
        // accounting for block byte length limit
        let max_block_byte_len = u64::from(chain_config.max_block_size);
        let mut block_byte_len = 0;

        // add each tx to its namespace
        let mut ns_builders = BTreeMap::<NamespaceId, NsPayloadBuilder>::new();
        let mut deferred = 0usize;
        for tx in transactions {
            let opens_new_ns = !ns_builders.contains_key(&tx.namespace());
            if opens_new_ns && ns_builders.len() >= MAX_NAMESPACES_PER_BLOCK {
                deferred += 1;
                continue;
            }

            let tx_size = tx.size_in_block(opens_new_ns);

            if tx_size > max_block_byte_len {
                // skip this transaction since it exceeds the block size limit
                tracing::warn!(
                    "skip the transaction to fit in maximum block byte length \
                     {max_block_byte_len}, transaction size {tx_size}"
                );
                continue;
            }

            // accounting for block byte length limit
            block_byte_len += tx_size;
            if block_byte_len > max_block_byte_len {
                tracing::warn!(
                    "transactions truncated to fit in maximum block byte length \
                     {max_block_byte_len}"
                );
                break;
            }

            let ns_builder = ns_builders.entry(tx.namespace()).or_default();
            ns_builder.append_tx(tx);
        }
        if deferred > 0 {
            tracing::debug!(deferred, "namespace limit reached");
        }

        // build block payload and namespace table
        let len = ns_builders.values().map(NsPayloadBuilder::byte_len).sum();
        // Perf: one allocation, filled in place.
        let mut payload: Arc<[u8]> = iter::repeat_n(0, len).collect();
        let out = Arc::get_mut(&mut payload).expect("freshly allocated Arc is unique");
        let mut end = 0;
        let mut ns_table_builder = NsTableBuilder::new();
        for (ns_id, ns_builder) in ns_builders {
            end += ns_builder.write_into(&mut out[end..])?;
            ns_table_builder.append_entry(ns_id, end);
        }
        let ns_table = ns_table_builder.into_ns_table();
        let metadata = ns_table.clone();
        Ok((
            Self {
                raw_payload: payload,
                ns_table,
            },
            metadata,
        ))
    }
}

/// Transaction count below which [`BlockPayload::transaction_commitments`] hashes
/// serially.
///
/// Splitting and joining across the rayon pool costs more than the handful of
/// Keccak256 rounds it would distribute, so small blocks — the common case — are
/// better off never leaving the calling thread. The parallel path exists for
/// recovery of large blocks, where this work is the serial tail between the
/// erasure decode and the vote.
pub(crate) const MIN_PARALLEL_TRANSACTIONS: usize = 32;

/// Payload size from which [`BlockPayload::transaction_commitments`] hashes in
/// parallel regardless of transaction count; a few large transactions are slow to
/// hash serially.
pub(crate) const MIN_PARALLEL_BYTES: usize = 1 << 20;

#[async_trait]
impl BlockPayload<SeqTypes> for Payload {
    // TODO BlockPayload trait eliminate unneeded args, return vals of type
    // `Self::Metadata` https://github.com/EspressoSystems/HotShot/issues/3300
    type Error = BlockBuildingError;
    type Transaction = Transaction;
    type Instance = NodeState;
    type Metadata = NsTable;
    type ValidatedState = ValidatedState;

    async fn from_transactions(
        transactions: &[Self::Transaction],
        validated_state: &Self::ValidatedState,
        instance_state: &Self::Instance,
    ) -> Result<(Self, Self::Metadata), Self::Error> {
        let validated_state_cf = validated_state.chain_config;
        let instance_state_cf = instance_state.chain_config;

        let chain_config = if validated_state_cf.commit() == instance_state_cf.commit() {
            instance_state_cf
        } else {
            match validated_state_cf.resolve() {
                Some(cf) => cf,
                None => instance_state
                    .state_catchup
                    .as_ref()
                    .fetch_chain_config(validated_state_cf.commit())
                    .await
                    .map_err(|err| BlockBuildingError::MissingChainConfig(format!("{err:#}")))?,
            }
        };

        Self::from_transactions_sync(transactions, chain_config)
    }

    fn from_bytes(block_payload_bytes: &[u8], ns_table: &Self::Metadata) -> Self {
        Self {
            raw_payload: block_payload_bytes.into(),
            ns_table: ns_table.clone(),
        }
    }

    fn empty() -> (Self, Self::Metadata) {
        let payload = Self::from_transactions_sync(&[], Default::default())
            .unwrap()
            .0;

        let ns_table = payload.ns_table().clone();
        (payload, ns_table)
    }

    fn builder_commitment(&self, metadata: &Self::Metadata) -> BuilderCommitment {
        let ns_table_bytes = self.ns_table.encode();

        // TODO `metadata_bytes` equals `ns_table_bytes`, so we are
        // double-hashing the ns_table. Why? To maintain serialization
        // compatibility.
        // https://github.com/EspressoSystems/espresso-network/issues/1576
        let metadata_bytes = metadata.encode();

        let mut digest = sha2::Sha256::new();
        digest.update((self.raw_payload.len() as u64).to_le_bytes());
        digest.update((ns_table_bytes.len() as u64).to_le_bytes());
        digest.update((metadata_bytes.len() as u64).to_le_bytes()); // https://github.com/EspressoSystems/espresso-network/issues/1576
        digest.update(&self.raw_payload);
        digest.update(ns_table_bytes);
        digest.update(metadata_bytes); // https://github.com/EspressoSystems/espresso-network/issues/1576
        BuilderCommitment::from_raw_digest(digest.finalize())
    }

    fn transactions<'a>(
        &'a self,
        metadata: &'a Self::Metadata,
    ) -> impl 'a + Iterator<Item = Self::Transaction> {
        self.enumerate(metadata).map(|(_, t)| t)
    }

    /// The per-transaction Keccak256 is the serial tail of block recovery: it
    /// runs between the parallel erasure decode and the vote, and grows linearly
    /// with the block's transaction count. Each hash is independent. Each runs
    /// in a `tx_hash` debug span.
    ///
    /// Indices are materialized first — an `NsIndex` plus a position, far smaller
    /// than the transactions themselves — so only the hashing goes wide, and only
    /// past [`MIN_PARALLEL_TRANSACTIONS`] or [`MIN_PARALLEL_BYTES`].
    ///
    /// Order must match [`Self::transactions`]: callers pair a commitment index
    /// with a transaction index. `par_iter` is an indexed parallel iterator, so
    /// `collect` preserves it, and the index sequence is `iter`'s, exactly as the
    /// serial default gets it through `enumerate`.
    fn transaction_commitments(
        &self,
        metadata: &Self::Metadata,
    ) -> Vec<Commitment<Self::Transaction>> {
        use p3_maybe_rayon::prelude::*;

        // `iter` only yields in-bounds indices; the same assumption `enumerate`
        // documents and unwraps on. Both branches resolve through this, so they
        // cannot disagree on contents or order.
        let commit = |index: &Index| {
            let _span = tracing::debug_span!("tx_hash").entered();
            self.transaction(index)
                .expect("index yielded by iter must resolve to a transaction")
                .commit()
        };

        let indices: Vec<Index> = QueryablePayload::iter(self, metadata).collect();
        if indices.len() < MIN_PARALLEL_TRANSACTIONS && self.raw_payload.len() < MIN_PARALLEL_BYTES
        {
            return indices.iter().map(commit).collect();
        }
        indices.par_iter().map(commit).collect()
    }

    /// Counts the indices `iter` yields. The default builds every transaction, copying its
    /// bytes, only to count it.
    fn num_transactions(&self, metadata: &Self::Metadata) -> usize {
        QueryablePayload::len(self, metadata)
    }

    fn txn_bytes(&self) -> usize {
        self.raw_payload.len()
    }
}

impl QueryablePayload<SeqTypes> for Payload {
    // TODO changes to QueryablePayload trait:
    // https://github.com/EspressoSystems/hotshot-query-service/issues/639
    type Iter<'a> = Iter<'a>;
    type InclusionProof = TxProof;

    fn len(&self, _meta: &Self::Metadata) -> usize {
        // Counting txs is nontrivial. The easiest solution is to consume an
        // iterator. If performance is a concern then we could cache this count
        // on construction of `Payload`.
        self.iter(_meta).count()
    }

    fn iter<'a>(&'a self, _meta: &'a Self::Metadata) -> Self::Iter<'a> {
        Iter::new(self)
    }

    fn transaction(&self, _meta: &Self::Metadata, index: &Index) -> Option<Self::Transaction> {
        self.transaction(index)
    }

    fn transaction_proof(
        &self,
        _meta: &Self::Metadata,
        vid: &VidCommonQueryData<SeqTypes>,
        index: &Index,
    ) -> Option<Self::InclusionProof> {
        let proof = TxProof::new(index, self, vid.common())?.1;
        Some(proof)
    }
}

impl std::fmt::Display for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:#?}")
    }
}

impl EncodeBytes for Payload {
    fn encode(&self) -> Arc<[u8]> {
        Arc::clone(&self.raw_payload)
    }
}

impl PayloadByteLen {
    /// Extract payload byte length from a [`ADVZCommon`] and construct a new [`Self`] from it.
    pub fn from_vid_common(common: &ADVZCommon) -> Self {
        Self(usize::try_from(ADVZScheme::get_payload_byte_len(common)).unwrap())
    }

    #[allow(clippy::result_unit_err)]
    /// Is the payload byte length declared in a [`ADVZCommon`] equal [`Self`]?
    pub fn is_consistent(&self, common: &ADVZCommon) -> bool {
        // failure to convert to usize implies that `common` cannot be
        // consistent with `self`.
        let expected = match usize::try_from(ADVZScheme::get_payload_byte_len(common)) {
            Ok(n) => n,
            Err(_) => {
                tracing::warn!(
                    "ADVZCommon byte len u32 {} should convert to usize",
                    ADVZScheme::get_payload_byte_len(common)
                );
                return false;
            },
        };

        self.0 == expected
    }

    /// The length of a payload of `n` bytes.
    pub fn from_usize(n: usize) -> Self {
        Self(n)
    }

    pub fn as_usize(&self) -> usize {
        self.0
    }
}

#[cfg(any(test, feature = "testing"))]
impl hotshot_types::traits::block_contents::TestableBlock<SeqTypes> for Payload {
    fn genesis() -> Self {
        BlockPayload::empty().0
    }

    fn txn_count(&self) -> u64 {
        self.len(&self.ns_table) as u64
    }
}

#[cfg(any(test, feature = "testing"))]
impl Payload {
    pub fn ns_table_mut(&mut self) -> &mut NsTable {
        &mut self.ns_table
    }
}

#[cfg(test)]
mod test;
