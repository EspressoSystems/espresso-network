//! Reads from the store, which wait as a request may for what the store lacks yet.
//!
//! A [`Follower`] keeps the store's bounds as of its latest change, so a reader knows the newest
//! height without asking, and a stream learns when a height arrives. A read of a height goes to
//! the store, unless the reader read its record ahead, as a range request and a stream do, with
//! the records of many heights in one request.

use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    future::Future,
    ops::Range,
    sync::Arc,
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use committable::Committable;
use espresso_api::{NsPlace, error::to_status, proto};
use espresso_types::{Header, NamespaceId, Payload, PayloadByteLen, SeqTypes, Transaction};
use futures::stream::{self, BoxStream, StreamExt};
use hotshot_query_service_types::availability::{
    BlockQueryData, BlockSummaryQueryData, LeafQueryData, NamespaceInfo, VidCommonQueryData,
};
use hotshot_types::{
    data::{BlockNumber, VidCommon},
    traits::block_contents::{BlockHeader, BlockPayload},
    vid::avidm_gf2::{AvidmGf2Common, AvidmGf2Scheme},
};
use store_api::{
    Bounds, Item, Lookup, Parts, PayloadInfo, Record, Store, TRANSACTION_PLACES_LIMIT,
    TransactionLocation, TransactionPlace,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout_at},
};
use tonic::Status;

use crate::{
    payload::ByteStream,
    request::{BlockKey, TransactionKey},
};

/// How long a single read waits for what the store lacks of a height it has.
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// How many times in a row reading a payload's bytes for a transaction stream may fail before the
/// stream gives up.
const BYTE_READ_RETRIES: u32 = 5;

/// How long the follower waits before following the store again after it failed.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Transactions as they are read.
pub(crate) type TransactionStream = BoxStream<'static, Result<proto::TransactionResponse, Status>>;

/// A reader of `store`, and the follower that keeps it informed of the store's bounds.
pub(crate) fn follow(store: Arc<dyn Store>) -> (Follower, Reader) {
    let (bounds, receiver) = watch::channel(None);
    let reader = Reader {
        store: store.clone(),
        bounds: receiver,
        http: crate::payload::client(),
        ahead: Arc::default(),
    };
    (Follower { store, bounds }, reader)
}

/// Reads the store's bounds after each of its changes.
pub(crate) struct Follower {
    store: Arc<dyn Store>,
    bounds: watch::Sender<Option<Bounds>>,
}

impl Follower {
    /// Follows the store for good, following it again whenever its changes end or fail.
    pub(crate) async fn run(self) -> Infallible {
        loop {
            if let Err(err) = self.follow().await {
                tracing::warn!("following the store failed: {err:#}");
            }
            sleep(RETRY_DELAY).await;
        }
    }

    /// Reads the bounds once the changes start, and again after each change, until they end.
    async fn follow(&self) -> anyhow::Result<()> {
        let mut changes = self.store.changes().await?;
        while changes.next().await.is_some() {
            let bounds = self.store.bounds().await?;
            self.bounds.send_replace(Some(bounds));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Reader {
    store: Arc<dyn Store>,

    /// The store's bounds, once the follower has read them.
    bounds: watch::Receiver<Option<Bounds>>,

    /// For payloads the store answers with where they are.
    http: reqwest::Client,

    /// The records read ahead, by height.
    ahead: Arc<BTreeMap<u64, Record>>,
}

/// How long a read waits for what the store lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// A moment for what the store lacks of a height it has, as a payload still on its way to the
    /// object store, and not at all for a height it lacks, for a single request.
    Briefly,

    /// Until the store has it, for a stream.
    Forever,
}

impl Reader {
    pub(crate) fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    /// The store's bounds, from the follower once it has read them.
    pub(crate) async fn bounds(&self) -> Result<Bounds, Status> {
        let bounds = *self.bounds.borrow();
        match bounds {
            Some(bounds) => Ok(bounds),
            None => self.store.bounds().await.map_err(to_status),
        }
    }

    /// The newest stored height.
    pub(crate) async fn newest(&self) -> Result<Option<u64>, Status> {
        Ok(self.bounds().await?.newest.map(|height| height.u64()))
    }

    /// This reader with the records of `heights` read ahead, as far as one answer of the store
    /// reaches.
    ///
    /// It stays as it is if the first height is among or between those it read ahead: a height
    /// between them is one the store lacked. A single height is not read ahead,
    /// since a read of it asks the store anyway. A read of a height not read ahead, or whose record
    /// lacks what the read needs, asks the store and waits as it would; so does every read if
    /// reading ahead fails.
    pub(crate) async fn read_ahead(&self, heights: Range<u64>) -> Reader {
        let first = self.ahead.first_key_value().map(|(&height, _)| height);
        let last = self.ahead.last_key_value().map(|(&height, _)| height);
        if first
            .zip(last)
            .is_some_and(|(first, last)| (first..=last).contains(&heights.start))
        {
            return self.clone();
        }
        let records = match heights.end.saturating_sub(heights.start) > 1 {
            true => {
                let range = BlockNumber::new(heights.start)..BlockNumber::new(heights.end);
                self.store.records(range).await.unwrap_or_else(|err| {
                    tracing::debug!("reading the records of {heights:?} ahead: {err:#}");
                    Vec::new()
                })
            },
            false => Vec::new(),
        };
        let ahead = records
            .into_iter()
            .map(|record| (record.height.u64(), record));
        Reader {
            ahead: Arc::new(ahead.collect()),
            ..self.clone()
        }
    }

    /// The height of the block `key` names. A height is taken as given; a commitment the store
    /// does not know is not found.
    pub(crate) async fn height(&self, key: &BlockKey) -> Result<u64, Status> {
        let lookup = match key {
            BlockKey::Height(height) => return Ok(*height),
            BlockKey::Header(commit) => Lookup::Header(*commit),
            BlockKey::Payload(commit) => Lookup::Payload(*commit),
            BlockKey::Leaf(commit) => Lookup::BlockHash(*commit),
        };
        self.store
            .height_of(&lookup)
            .await
            .map_err(to_status)?
            .map(|height| height.u64())
            .ok_or_else(|| Status::not_found(format!("no block with {key:?}")))
    }

    pub(crate) async fn item(&self, height: u64, wait: Wait) -> Result<Item, Status> {
        Ok(self.stored(height, wait.deadline(), |_| true).await?.0)
    }

    pub(crate) async fn leaf(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<LeafQueryData<SeqTypes>, Status> {
        let item = self.item(height, wait).await?;
        LeafQueryData::new(item.proposal, item.cert1)
            .map_err(|err| Status::internal(format!("stored certificate does not match: {err:#}")))
    }

    pub(crate) async fn block(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<BlockQueryData<SeqTypes>, Status> {
        let deadline = wait.deadline();
        let (item, _) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let header = item.proposal.block_header();
        let bytes = self.payload(height, header, None, deadline).await?;
        let payload = Payload::from_bytes(&bytes, header.metadata());
        Ok(BlockQueryData::new(header.clone(), payload))
    }

    /// The item of `height`, with what describes its payload, without reading the payload.
    ///
    /// It waits until the payload is in the object store, so a client can fetch the payload it
    /// describes.
    pub(crate) async fn described(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<(Item, PayloadInfo), Status> {
        let deadline = wait.deadline();
        let (item, parts) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let commitment = item.proposal.payload_commitment();
        let not_stored = || format!("the payload of height {height} is not available yet");
        crate::payload::until(deadline, not_stored, || async {
            let status = self.store.payload_status(&commitment).await?;
            Ok(status.stored.then_some(()))
        })
        .await?;
        let info = parts.payload_info.expect("waited for the payload's info");
        Ok((item, info))
    }

    /// The block of `height`, without its payload, which the payload route serves.
    pub(crate) async fn block_response(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<proto::BlockResponse, Status> {
        let (item, info) = self.described(height, wait).await?;
        Ok(espresso_api::block_by_info(
            item.proposal.block_header(),
            &info.blake3,
            info.size,
            info.num_transactions,
        ))
    }

    /// The payload of `height`, without its bytes, which the payload route serves.
    pub(crate) async fn payload_response(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<proto::PayloadResponse, Status> {
        let (item, info) = self.described(height, wait).await?;
        Ok(espresso_api::payload_by_info(
            item.proposal.block_header(),
            &info.blake3,
            info.size,
        ))
    }

    pub(crate) async fn vid_common(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<VidCommonQueryData<SeqTypes>, Status> {
        let (item, parts) = self
            .stored(height, wait.deadline(), |parts| parts.vid_common.is_some())
            .await?;
        let common = parts.vid_common.expect("waited for the VID common data");
        Ok(VidCommonQueryData::new(
            item.proposal.block_header().clone(),
            common,
        ))
    }

    /// The proof of `namespace` in the block at `height`, empty if the block has no such
    /// namespace. A namespace too large to carry inline is referenced as a range of the payload,
    /// and its bytes are not read.
    pub(crate) async fn namespace_proof(
        &self,
        height: u64,
        namespace: NamespaceId,
        wait: Wait,
    ) -> Result<proto::NamespaceProofResponse, Status> {
        let deadline = wait.deadline();
        let (item, parts) = self
            .stored(height, deadline, |parts| {
                parts.vid_common.is_some() && parts.payload_info.is_some()
            })
            .await?;
        let Some(VidCommon::V2(common)) = &parts.vid_common else {
            return Err(Status::internal("the VID common data is not AvidmGf2's"));
        };
        let header = item.proposal.block_header();
        let index = ns_position(header, namespace);
        let Some(index) = index.filter(|&index| common.ns_lens().get(index) > Some(&0)) else {
            return Ok(proto::NamespaceProofResponse::default());
        };
        let (proof, _) = self
            .prove_namespace(height, header, common, index, deadline)
            .await?;
        Ok(proto::NamespaceProofResponse {
            proof: Some(proto::NsProof {
                proof: Some(proto::ns_proof::Proof::V2(proof)),
            }),
        })
    }

    /// Where the transaction `key` names is: by its position, once the store has indexed the
    /// block's payload; by its hash, in the earliest stored block that holds it.
    pub(crate) async fn place(
        &self,
        key: &TransactionKey,
        wait: Wait,
    ) -> Result<TransactionPlace, Status> {
        match *key {
            TransactionKey::Position(height, index) => {
                self.stored(height, wait.deadline(), |parts| {
                    parts.payload_info.is_some()
                })
                .await?;
                let place = self.store.transaction_at(BlockNumber::new(height), index);
                place.await.map_err(to_status)?.ok_or_else(|| {
                    Status::not_found(format!("block {height} has no transaction {index}"))
                })
            },
            TransactionKey::Hash(hash) => self
                .store
                .find_transaction(&hash)
                .await
                .map_err(to_status)?
                .ok_or_else(|| Status::not_found(format!("no stored block holds {hash}"))),
        }
    }

    /// The transaction at `place`, reading only its bytes.
    pub(crate) async fn transaction(
        &self,
        place: &TransactionPlace,
        wait: Wait,
    ) -> Result<proto::TransactionResponse, Status> {
        let (header, transaction) = self.transaction_of(place, wait).await?;
        Ok(espresso_api::transaction_by_place(
            &header,
            &transaction,
            place.position,
            pos_in_namespace(&place.location)?,
        ))
    }

    /// The transaction at `place`, with the header of its block, reading only its bytes.
    pub(crate) async fn transaction_of(
        &self,
        place: &TransactionPlace,
        wait: Wait,
    ) -> Result<(Header, Transaction), Status> {
        let (height, location) = (place.height.u64(), &place.location);
        let deadline = wait.deadline();
        let (item, _) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let header = item.proposal.block_header();
        let range = Some(location.range.clone());
        let bytes = self.payload(height, header, range, deadline).await?;
        let transaction = Transaction::new(location.namespace, bytes.to_vec());
        Ok((header.clone(), transaction))
    }

    /// The transaction at `place` with its proof.
    ///
    /// The proof is its namespace's proof, which references the namespace's bytes if it is too
    /// large to carry inline, so at most the namespace's bytes are read.
    pub(crate) async fn transaction_proof(
        &self,
        place: &TransactionPlace,
        wait: Wait,
    ) -> Result<proto::TransactionWithProofResponse, Status> {
        let (height, index, location) = (place.height.u64(), place.position, &place.location);
        let deadline = wait.deadline();
        let (item, parts) = self
            .stored(height, deadline, |parts| {
                parts.vid_common.is_some() && parts.payload_info.is_some()
            })
            .await?;
        let Some(VidCommon::V2(common)) = &parts.vid_common else {
            return Err(Status::internal("the VID common data is not AvidmGf2's"));
        };
        let header = item.proposal.block_header();
        let ns_index = ns_position(header, location.namespace).ok_or_else(|| {
            Status::internal(format!(
                "block {height} has no namespace {}",
                location.namespace
            ))
        })?;
        let (ns_proof, ns_range) = self
            .prove_namespace(height, header, common, ns_index, deadline)
            .await?;
        let bytes = match ns_proof.ns_payload.is_empty() {
            true => {
                let range = Some(location.range.clone());
                self.payload(height, header, range, deadline).await?
            },
            false => {
                let start = location.range.start.checked_sub(ns_range.start);
                let end = location.range.end.checked_sub(ns_range.start);
                let within = start
                    .zip(end)
                    .and_then(|(start, end)| ns_proof.ns_payload.get(start as usize..end as usize));
                let within = within.ok_or_else(|| {
                    Status::internal(format!(
                        "transaction {index} of {height} is not in its namespace"
                    ))
                })?;
                Bytes::copy_from_slice(within)
            },
        };
        let transaction = Transaction::new(location.namespace, bytes.to_vec());
        let pos_in_namespace = pos_in_namespace(location)?;
        let response =
            espresso_api::transaction_by_place(header, &transaction, index, pos_in_namespace);
        Ok(proto::TransactionWithProofResponse {
            transaction: response.transaction,
            hash: response.hash,
            index: response.index,
            block_hash: response.block_hash,
            block_height: response.block_height,
            namespace: response.namespace,
            pos_in_namespace: response.pos_in_namespace,
            proof: Some(espresso_api::avidm_gf2_tx_proof(pos_in_namespace, ns_proof)),
        })
    }

    /// The summary of the block at `height`, from the store's totals of its namespaces, or `None`
    /// if the store has none, as of a payload it refused to index.
    pub(crate) async fn block_summary(
        &self,
        height: u64,
        wait: Wait,
    ) -> Result<Option<BlockSummaryQueryData<SeqTypes>>, Status> {
        let deadline = wait.deadline();
        let (item, parts) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let info = parts.payload_info.expect("waited for the payload's info");
        let totals = self.store.height_totals(BlockNumber::new(height)).await;
        let Some(totals) = totals.map_err(to_status)?.filter(|totals| !totals.refused) else {
            return Ok(None);
        };
        let namespaces = totals.namespaces.into_iter().map(|(namespace, totals)| {
            let info = NamespaceInfo {
                num_transactions: totals.transactions,
                size: totals.bytes,
            };
            (namespace, info)
        });
        let header = item.proposal.block_header().clone();
        Ok(Some(BlockSummaryQueryData {
            hash: header.commit(),
            header,
            size: info.size,
            num_transactions: info.num_transactions,
            namespaces: namespaces.collect(),
        }))
    }

    /// The transactions of the block at `height`, those of `namespace` only if given, or `None`
    /// if the store has not indexed the block's payload, or refused to.
    ///
    /// Each transaction is sent once its bytes have arrived. The bytes are read as a stream, from
    /// the first byte a transaction needs, and dropped once passed, so the stream holds about one
    /// transaction at a time. The places of the transactions come from the store a page at a
    /// time, until as many as the store counted have come.
    pub(crate) async fn transactions(
        &self,
        height: u64,
        namespace: Option<NamespaceId>,
        wait: Wait,
    ) -> Result<Option<TransactionStream>, Status> {
        let deadline = wait.deadline();
        let (item, parts) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let info = parts.payload_info.expect("waited for the payload's info");
        let totals = self.store.height_totals(BlockNumber::new(height)).await;
        let Some(totals) = totals.map_err(to_status)?.filter(|totals| !totals.refused) else {
            return Ok(None);
        };
        let counted: u64 = totals
            .namespaces
            .iter()
            .filter(|(id, _)| namespace.is_none_or(|namespace| *id == namespace))
            .map(|(_, totals)| totals.transactions)
            .sum();
        if counted == 0 {
            return Ok(Some(stream::empty().boxed()));
        }
        let header = item.proposal.block_header().clone();
        let ns_table = header.ns_table();
        let end = match namespace.and_then(|namespace| ns_table.find_ns_id(&namespace)) {
            Some(index) => {
                let size = usize::try_from(info.size)
                    .map_err(|_| Status::internal("payload too large"))?;
                let range = ns_table.ns_range(&index, &PayloadByteLen::from_usize(size));
                range.as_block_range().end as u64
            },
            None => info.size,
        };
        let cutter = Cutter {
            reader: self.clone(),
            header,
            namespace,
            deadline,
            end,
            places: VecDeque::new(),
            remaining: counted,
            from: 0,
            bytes: None,
            buffer: BytesMut::new(),
            buffer_start: 0,
        };
        let transactions = stream::unfold(Some(cutter), |cutter| async move {
            let mut cutter = cutter?;
            match cutter.next().await {
                Ok(Some(transaction)) => Some((Ok(transaction), Some(cutter))),
                Ok(None) => None,
                Err(status) => Some((Err(status), None)),
            }
        });
        Ok(Some(transactions.boxed()))
    }

    /// The values `read` gives for the heights from `from` on, in order, each once the store has
    /// it. The stream ends after the first error, so a subscriber cannot miss a height unawares.
    ///
    /// Behind the newest height, it reads the records ahead, one answer of the store at a time.
    pub(crate) fn stream<T, F, Fut>(
        &self,
        from: u64,
        read: F,
    ) -> BoxStream<'static, Result<T, Status>>
    where
        T: Send + 'static,
        F: Fn(Reader, u64) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, Status>> + Send + 'static,
    {
        let read = Arc::new(read);
        stream::unfold(Some((self.clone(), from)), move |state| {
            let read = read.clone();
            async move {
                let (reader, height) = state?;
                let reader = match reader.newest().await {
                    Ok(newest) => {
                        let end = newest.map_or(height, |newest| height.max(newest + 1));
                        reader.read_ahead(height..end).await
                    },
                    Err(status) => return Some((Err(status), None)),
                };
                let value = read(reader.clone(), height).await;
                let next = value.is_ok().then_some((reader, height + 1));
                Some((value, next))
            }
        })
        .boxed()
    }

    /// The proof of the namespace at `index` of the block at `height`, whose header is `header`
    /// and VID common data `common`, and the namespace's bytes in the payload.
    ///
    /// The proof needs the rest of the payload only through the namespace commitments in the VID
    /// common data, so at most the namespace's own bytes are read, and none of a namespace too
    /// large to carry inline.
    async fn prove_namespace(
        &self,
        height: u64,
        header: &Header,
        common: &AvidmGf2Common,
        index: usize,
        deadline: Option<Instant>,
    ) -> Result<(proto::NsProofPayload, Range<u64>), Status> {
        let proving = |err| Status::internal(format!("proving the namespace failed: {err}"));
        let range = AvidmGf2Scheme::namespace_range(common, index).map_err(proving)?;
        let place = NsPlace {
            payload_commitment: header.payload_commitment().to_string(),
            range: range.start as u64..range.end as u64,
        };
        let (ns_proof, ns_payload) = match place.is_large() {
            true => {
                let proof = AvidmGf2Scheme::namespace_merkle_proof(common, index);
                (proof.map_err(proving)?, Bytes::new())
            },
            false => {
                let range = Some(place.range.clone());
                let bytes = self.payload(height, header, range, deadline).await?;
                let proof = AvidmGf2Scheme::namespace_proof_of(common, bytes.to_vec(), index);
                (proof.map_err(proving)?.ns_proof, bytes)
            },
        };
        let mut proof = proto::NsProofPayload {
            ns_index: index as u64,
            ns_proof: ns_proof.to_string(),
            ns_payload,
            ns_payload_ref: None,
        };
        proof.reference_if_large(&place);
        Ok((proof, place.range))
    }

    /// The payload of the block at `height`, whose header is `header`, or `range` of it, once
    /// the store serves it by `deadline`: a payload the store describes can still be on its way
    /// to the object store.
    async fn payload(
        &self,
        height: u64,
        header: &Header,
        range: Option<Range<u64>>,
        deadline: Option<Instant>,
    ) -> Result<Bytes, Status> {
        let commitment = header.payload_commitment();
        let not_stored = || format!("the payload of height {height} is not available yet");
        crate::payload::until(deadline, not_stored, || {
            crate::payload::read(&*self.store, &self.http, &commitment, range.clone())
        })
        .await
    }

    /// The item and parts of `height` once the parts are as `complete` requires.
    ///
    /// A record read ahead serves if its parts are complete. A height the store lacks is not found
    /// if `deadline` is given, and waited for otherwise. A stored height whose parts are not
    /// complete is waited for until `deadline`.
    async fn stored(
        &self,
        height: u64,
        deadline: Option<Instant>,
        complete: impl Fn(&Parts) -> bool,
    ) -> Result<(Item, Parts), Status> {
        let mut changes = self.bounds.clone();
        loop {
            // Marked seen before reading, so a change after the read is not missed.
            changes.borrow_and_update();
            let bounds = self.bounds().await?;
            if height < bounds.floor.u64() {
                return Err(Status::not_found(format!("height {height} is pruned")));
            }
            if let Some(record) = self.ahead.get(&height) {
                let parts = record.parts().map_err(to_status)?;
                if complete(&parts) {
                    return Ok((record.item().map_err(to_status)?, parts));
                }
            }
            // A waiting read skips a height past the newest the follower has seen: the follower
            // reads the bounds after each commit, so the next change says when it may be stored.
            // A single read asks the store, which may be ahead of the follower.
            let past_newest = bounds.newest.is_none_or(|newest| height > newest.u64());
            let record = match past_newest && deadline.is_none() {
                true => None,
                false => self
                    .store
                    .record(BlockNumber::new(height))
                    .await
                    .map_err(to_status)?,
            };
            let lacking = match record {
                Some(record) => {
                    let parts = record.parts().map_err(to_status)?;
                    if complete(&parts) {
                        return Ok((record.item().map_err(to_status)?, parts));
                    }
                    format!("height {height} is not complete yet")
                },
                None if deadline.is_some() => {
                    return Err(Status::not_found(format!("height {height} is not stored")));
                },
                None => String::new(),
            };
            let changed = match deadline {
                Some(deadline) => timeout_at(deadline, changes.changed())
                    .await
                    .map_err(|_| Status::not_found(lacking))?,
                None => changes.changed().await,
            };
            changed.map_err(|_| Status::unavailable("the store is no longer followed"))?;
        }
    }
}

impl Wait {
    /// When a read that waits as this says gives up.
    pub(crate) fn deadline(self) -> Option<Instant> {
        match self {
            Wait::Briefly => Some(Instant::now() + READ_TIMEOUT),
            Wait::Forever => None,
        }
    }
}

/// Cuts the transactions of one block out of its payload's bytes as they arrive.
struct Cutter {
    reader: Reader,
    header: Header,

    /// The namespace whose transactions are cut, or all if `None`.
    namespace: Option<NamespaceId>,

    /// Until when reads wait for the payload, if they give up.
    deadline: Option<Instant>,

    /// The byte after the last any transaction to cut may need.
    end: u64,

    /// The places of the transactions not cut yet, of the pages read so far.
    places: VecDeque<TransactionPlace>,

    /// How many places the store counted that have not been read yet, from position `from` on.
    remaining: u64,
    from: u64,

    /// The payload's bytes as they arrive, once opened; `buffer` holds those arrived and not
    /// passed yet, from `buffer_start` on.
    bytes: Option<ByteStream>,
    buffer: BytesMut,
    buffer_start: u64,
}

impl Cutter {
    /// The next transaction, or `None` after the last.
    ///
    /// Bytes before a transaction that no transaction holds are skipped as they arrive. When
    /// reading the bytes fails, they are opened again from the first byte not read, up to
    /// [`BYTE_READ_RETRIES`] times in a row.
    async fn next(&mut self) -> Result<Option<proto::TransactionResponse>, Status> {
        let height = self.header.height();
        if self.places.is_empty() && self.remaining > 0 {
            let page = self.reader.store.transaction_places(
                BlockNumber::new(height),
                self.namespace,
                self.from,
                TRANSACTION_PLACES_LIMIT,
            );
            let page = page.await.map_err(to_status)?;
            let Some(last) = page.last() else {
                return Err(Status::internal(format!(
                    "the store has fewer transactions of height {height} than it counted"
                )));
            };
            self.from = last.position + 1;
            self.remaining = self.remaining.saturating_sub(page.len() as u64);
            self.places.extend(page);
        }
        let Some(place) = self.places.pop_front() else {
            return Ok(None);
        };
        let range = place.location.range.clone();
        let bytes = if range.is_empty() {
            Bytes::new()
        } else if range.start < self.buffer_start {
            // Only transactions that overlap start before bytes already passed.
            let range = Some(range);
            self.reader
                .payload(height, &self.header, range, self.deadline)
                .await?
        } else {
            let mut failures = 0;
            while self.buffer_start + (self.buffer.len() as u64) < range.end {
                if self.bytes.is_none() {
                    if self.buffer.is_empty() {
                        self.buffer_start = range.start;
                    }
                    let at = self.buffer_start + self.buffer.len() as u64;
                    let commitment = self.header.payload_commitment();
                    let reader = &self.reader;
                    let not_stored =
                        || format!("the payload of height {height} is not available yet");
                    let opened = crate::payload::until(self.deadline, not_stored, || {
                        let range = Some(at..self.end);
                        crate::payload::open(&*reader.store, &reader.http, &commitment, range)
                    });
                    self.bytes = Some(opened.await?);
                }
                let bytes = self.bytes.as_mut().expect("opened");
                match bytes.next().await {
                    Some(Ok(mut chunk)) => {
                        failures = 0;
                        let at = self.buffer_start + self.buffer.len() as u64;
                        if self.buffer.is_empty() && at < range.start {
                            let skip = (range.start - at).min(chunk.len() as u64);
                            chunk.advance(skip as usize);
                            self.buffer_start = at + skip;
                        }
                        self.buffer.extend_from_slice(&chunk);
                    },
                    Some(Err(err)) if failures < BYTE_READ_RETRIES => {
                        failures += 1;
                        tracing::debug!("reading the payload of height {height} again: {err:#}");
                        self.bytes = None;
                    },
                    Some(Err(err)) => return Err(to_status(err)),
                    None => {
                        return Err(Status::internal(format!(
                            "the payload of height {height} ended before its transactions"
                        )));
                    },
                }
            }
            self.buffer
                .advance((range.start - self.buffer_start) as usize);
            self.buffer_start = range.end;
            self.buffer
                .split_to((range.end - range.start) as usize)
                .freeze()
        };
        let transaction = Transaction::new(place.location.namespace, bytes.to_vec());
        Ok(Some(espresso_api::transaction_by_place(
            &self.header,
            &transaction,
            place.position,
            pos_in_namespace(&place.location)?,
        )))
    }
}

/// The position of `namespace` in the namespace table of the block whose header is `header`.
fn ns_position(header: &Header, namespace: NamespaceId) -> Option<usize> {
    let ns_table = header.ns_table();
    ns_table
        .iter()
        .position(|index| ns_table.read_ns_id_unchecked(&index) == namespace)
}

/// The position in its namespace of the transaction at `location`.
fn pos_in_namespace(location: &TransactionLocation) -> Result<u32, Status> {
    u32::try_from(location.index_in_namespace)
        .map_err(|_| Status::internal("too many transactions in a namespace"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use store_api::{Parts, Store};

    use super::*;
    use crate::tests::{item_at, memory_store};

    /// Reading ahead reads one answer of the store, and keeps it for a height among or between
    /// those it holds; a single height is not read ahead.
    #[tokio::test]
    async fn reading_ahead_keeps_one_answer() {
        let store = memory_store();
        for height in [0, 1, 2, 4] {
            let item = item_at(height).await;
            store.save_block(&item, &Parts::default()).await.unwrap();
        }
        let (_, reader) = follow(Arc::new(store));
        let held = |reader: &Reader| reader.ahead.keys().copied().collect::<Vec<_>>();
        let reader = reader.read_ahead(0..5).await;
        assert_eq!(held(&reader), [0, 1, 2, 4]);
        let kept = reader.read_ahead(3..5).await;
        assert!(
            Arc::ptr_eq(&kept.ahead, &reader.ahead),
            "a gap is not read again"
        );
        assert_eq!(held(&reader.read_ahead(2..3).await), [0, 1, 2, 4]);
        assert_eq!(held(&reader.read_ahead(5..6).await), [0u64; 0]);
        assert_eq!(held(&reader.read_ahead(1..5).await), [0, 1, 2, 4]);
        assert_eq!(held(&reader.read_ahead(5..9).await), [0u64; 0]);
        let fresh = reader.read_ahead(9..9).await;
        assert_eq!(held(&fresh.read_ahead(1..4).await), [1, 2]);
    }
}
