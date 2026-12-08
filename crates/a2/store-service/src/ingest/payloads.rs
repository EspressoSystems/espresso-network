//! The payloads consensus offers before their blocks are decided.
//!
//! This service takes its share, makes each durable in the store by its commitment, and
//! acknowledges it, which lets consensus vote on the block. It indexes the payload's transactions
//! after, one payload at a time. Consensus never waits for that: a payload that finds
//! [`INDEX_QUEUE`] payloads waiting for the index is left unindexed, for
//! [`PayloadStore::index_missing`](crate::payload::PayloadStore::index_missing) to catch up on.

use std::net::SocketAddr;

use anyhow::{Context, anyhow, ensure};
use bytes::{Bytes, BytesMut};
use consensus_api::{
    DecideLogClient,
    proto::{AckPayloadRequest, PayloadHead, TakePayloadsRequest, payload_offer::Event},
};
use espresso_types::NsTable;
use futures::StreamExt;
use hotshot_types::data::VidCommitment;
use store_api::wire;
use tokio::{
    sync::mpsc::{self, error::TrySendError},
    time::sleep,
};

use super::RECONNECT_DELAY;
use crate::LocalStore;

/// How many held payloads wait for their index at most.
///
/// Each waits in memory, so this bounds what indexing that falls behind costs.
const INDEX_QUEUE: usize = 2;

/// A held payload to index: its commitment, its namespace table and its bytes.
type Held = (VidCommitment, NsTable, Bytes);

/// Takes payloads from the decide log at `addr` into `store`, reconnecting whenever the connection
/// fails, and indexes them.
pub async fn run(addr: SocketAddr, store: &LocalStore) -> anyhow::Error {
    let (queue, queued) = mpsc::channel(INDEX_QUEUE);
    tokio::select! {
        err = take_all(addr, store, &queue) => err,
        () = index(store, queued) => anyhow!("the payload indexer stopped"),
    }
}

/// Takes payloads until taking them fails for good, which it never does.
async fn take_all(
    addr: SocketAddr,
    store: &LocalStore,
    queue: &mpsc::Sender<Held>,
) -> anyhow::Error {
    loop {
        match take(addr, store, queue).await {
            Ok(()) => tracing::warn!(%addr, "payload stream ended; reconnecting"),
            Err(err) => tracing::warn!(%addr, "taking payloads failed; reconnecting: {err:#}"),
        }
        sleep(RECONNECT_DELAY).await;
    }
}

/// Indexes the payloads `queued` holds, one at a time, until the queue closes.
///
/// A payload that fails is left for the catch-up.
async fn index(store: &LocalStore, mut queued: mpsc::Receiver<Held>) {
    while let Some((commitment, ns_table, payload)) = queued.recv().await {
        let indexed = store.index_payload(&commitment, &ns_table, payload).await;
        if let Err(err) = indexed {
            tracing::warn!(%commitment, "indexing a payload failed: {err:#}");
        }
    }
}

/// Takes payloads until the stream ends or fails, and queues each held one to be indexed if there
/// is room.
///
/// Each payload comes as a head and then its chunks. A payload taken and not acknowledged goes to
/// another subscription, or to this one after it reconnects.
async fn take(
    addr: SocketAddr,
    store: &LocalStore,
    queue: &mpsc::Sender<Held>,
) -> anyhow::Result<()> {
    let mut client = DecideLogClient::connect(format!("http://{addr}"))
        .await
        .context("connecting to the decide log")?;
    let mut offers = client
        .take_payloads(TakePayloadsRequest {})
        .await?
        .into_inner();
    let mut receiving: Option<(PayloadHead, BytesMut)> = None;
    while let Some(offer) = offers.next().await {
        let event = offer?
            .event
            .ok_or_else(|| anyhow!("a payload offer without an event"))?;
        match (event, receiving.as_mut()) {
            (Event::Head(head), None) => {
                // The size is the node's word, so it is not trusted with the allocation.
                let capacity = usize::try_from(head.size)?.min(wire::MAX_MESSAGE_SIZE);
                receiving = Some((head, BytesMut::with_capacity(capacity)));
            },
            (Event::Chunk(chunk), Some((head, payload))) => {
                payload.extend_from_slice(&chunk.data);
                ensure!(
                    payload.len() as u64 <= head.size,
                    "a payload longer than announced"
                );
            },
            (Event::Head(_), Some(_)) => anyhow::bail!("a payload ended early"),
            // An empty payload is complete with its head, whether or not an empty chunk follows.
            (Event::Chunk(chunk), None) if chunk.data.is_empty() => continue,
            (Event::Chunk(_), None) => anyhow::bail!("a payload chunk without a head"),
        }
        let Some((head, payload)) =
            receiving.take_if(|(head, payload)| payload.len() as u64 == head.size)
        else {
            continue;
        };
        let commitment: VidCommitment =
            wire::decode(&head.payload_commitment).context("decoding a payload commitment")?;
        let ns_table = NsTable::from_bytes_unchecked(&head.ns_table);
        let payload = payload.freeze();
        store
            .hold_payload(&commitment, &ns_table, payload.clone())
            .await?;
        let ack = AckPayloadRequest {
            view: head.view,
            payload_commitment: head.payload_commitment,
        };
        client.ack_payload(ack).await?;
        // Consensus waits for the acknowledgement and not for the index.
        match queue.try_send((commitment, ns_table, payload)) {
            Ok(()) => {},
            Err(TrySendError::Full(_)) => {
                tracing::debug!(%commitment, "indexing is behind; leaving a payload unindexed");
            },
            Err(TrySendError::Closed(_)) => anyhow::bail!("the payload indexer stopped"),
        }
    }
    ensure!(
        receiving.is_none(),
        "the payload stream ended within a payload"
    );
    Ok(())
}
