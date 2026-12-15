//! Reads from the store, which wait as a request may for what the store lacks yet.
//!
//! A [`Follower`] keeps the store's bounds as of its latest change, so a reader knows the newest
//! height without asking, and a stream learns when a height arrives. Every read of a height goes
//! to the store.

use std::{
    collections::HashMap, convert::Infallible, future::Future, ops::Range, sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use espresso_api::{NsPlace, error::to_status, proto};
use espresso_types::{
    Header, NamespaceId, NsPayload, Payload, PayloadByteLen, SeqTypes, Transaction,
};
use futures::stream::{self, BoxStream, StreamExt};
use hotshot_query_service_types::availability::{
    BlockQueryData, LeafQueryData, VidCommonQueryData,
};
use hotshot_types::{
    data::{BlockNumber, VidCommon},
    traits::block_contents::{BlockHeader, BlockPayload},
    vid::avidm_gf2::{AvidmGf2Common, AvidmGf2Scheme},
};
use store_api::{
    Bounds, Item, Lookup, Parts, PayloadInfo, Store, TransactionLocation, TransactionPlace,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout_at},
};
use tonic::Status;

use crate::request::{BlockKey, TransactionKey};

/// How long a single read waits for what the store lacks of a height it has.
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the follower waits before following the store again after it failed.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// A reader of `store`, and the follower that keeps it informed of the store's bounds.
pub(crate) fn follow(store: Arc<dyn Store>) -> (Follower, Reader) {
    let (bounds, receiver) = watch::channel(None);
    let reader = Reader {
        store: store.clone(),
        bounds: receiver,
        http: crate::payload::client(),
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
        let (height, location) = (place.height.u64(), &place.location);
        let deadline = wait.deadline();
        let (item, _) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let header = item.proposal.block_header();
        let range = Some(location.range.clone());
        let bytes = self.payload(height, header, range, deadline).await?;
        let transaction = Transaction::new(location.namespace, bytes.to_vec());
        Ok(espresso_api::transaction_by_place(
            header,
            &transaction,
            place.position,
            pos_in_namespace(location)?,
        ))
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
    ) -> Result<Option<proto::BlockSummaryResponse>, Status> {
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
            let info = proto::NamespaceInfo {
                num_transactions: totals.transactions,
                size: totals.bytes,
            };
            (namespace, info)
        });
        Ok(Some(espresso_api::block_summary_by_info(
            item.proposal.block_header(),
            info.size,
            info.num_transactions,
            namespaces,
        )))
    }

    /// The transactions of `namespace` in the block at `height`, reading only the namespace's
    /// bytes, or `None` if the store has no totals of the block's namespaces, as of a payload it
    /// refused to index.
    ///
    /// A transaction's index in the block counts the transactions of the namespaces before
    /// `namespace` in the namespace table.
    pub(crate) async fn namespace_transactions(
        &self,
        height: u64,
        namespace: NamespaceId,
        wait: Wait,
    ) -> Result<Option<Vec<proto::TransactionResponse>>, Status> {
        let deadline = wait.deadline();
        let (item, parts) = self
            .stored(height, deadline, |parts| parts.payload_info.is_some())
            .await?;
        let info = parts.payload_info.expect("waited for the payload's info");
        let totals = self.store.height_totals(BlockNumber::new(height)).await;
        let Some(totals) = totals.map_err(to_status)?.filter(|totals| !totals.refused) else {
            return Ok(None);
        };
        let counts: HashMap<_, _> = totals
            .namespaces
            .into_iter()
            .map(|(namespace, totals)| (namespace, totals.transactions))
            .collect();
        let header = item.proposal.block_header();
        let ns_table = header.ns_table();
        let mut before = 0;
        let mut found = None;
        for index in ns_table.iter() {
            let id = ns_table.read_ns_id_unchecked(&index);
            if id == namespace {
                found = Some(index);
                break;
            }
            before += counts.get(&id).copied().unwrap_or(0);
        }
        let Some(index) = found.filter(|_| counts.contains_key(&namespace)) else {
            return Ok(Some(Vec::new()));
        };
        let size = usize::try_from(info.size).map_err(|_| Status::internal("payload too large"))?;
        let range = ns_table
            .ns_range(&index, &PayloadByteLen::from_usize(size))
            .as_block_range();
        let range = Some(range.start as u64..range.end as u64);
        let bytes = self.payload(height, header, range, deadline).await?;
        let transactions = NsPayload::from_bytes_slice(&bytes).export_all_txs(&namespace);
        transactions
            .iter()
            .enumerate()
            .map(|(position, transaction)| {
                let pos_in_namespace = u32::try_from(position)
                    .map_err(|_| Status::internal("too many transactions in a namespace"))?;
                Ok(espresso_api::transaction_by_place(
                    header,
                    transaction,
                    before + position as u64,
                    pos_in_namespace,
                ))
            })
            .collect::<Result<_, _>>()
            .map(Some)
    }

    /// The values `read` gives for the heights from `from` on, in order, each once the store has
    /// it. The stream ends after the first error, so a subscriber cannot miss a height unawares.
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
        let reader = self.clone();
        let read = Arc::new(read);
        stream::unfold(Some(from), move |height| {
            let (reader, read) = (reader.clone(), read.clone());
            async move {
                let height = height?;
                let value = read(reader, height).await;
                let next = value.is_ok().then_some(height + 1);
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
    /// A height the store lacks is not found if `deadline` is given, and waited for otherwise. A
    /// stored height whose parts are not complete is waited for until `deadline`.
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
