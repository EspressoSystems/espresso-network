//! The payloads consensus offers before their blocks are decided.
//!
//! This service takes its share, makes each durable in the store by its commitment, and
//! acknowledges it, which lets consensus vote on the block. Each payload's chunks go to the store
//! as they arrive, and the store reads the payload's info and index from them on the way, so that
//! this service never holds a payload whole.

use std::net::SocketAddr;

use anyhow::{Context, anyhow, bail, ensure};
use bytes::Bytes;
use consensus_api::{
    DecideLogClient, MAX_PAYLOAD_OFFER_SIZE,
    proto::{AckPayloadRequest, PayloadOffer, TakePayloadsRequest, payload_offer::Event},
};
use espresso_types::NsTable;
use futures::{Stream, StreamExt, stream};
use hotshot_types::data::VidCommitment;
use store_api::wire;
use tokio::time::sleep;
use tonic::{Streaming, transport::Endpoint};

use super::RECONNECT_DELAY;
use crate::{LocalStore, payload::StagedBytes, with_causes};

/// The HTTP/2 flow-control window of the payload stream and of its connection.
///
/// With tonic's default of 2 MiB, the next chunk stops after 2 MiB while the store keeps the
/// current one, so receiving and keeping a payload take turns instead of overlapping. Consensus
/// sends a subscription one payload until it is acknowledged, which bounds what the window lets
/// in at one payload, so the window need only exceed a payload's chunks in flight.
pub(super) const WINDOW: u32 = 256 << 20;

/// The largest HTTP/2 frame the payload stream accepts, HTTP/2's own limit, so that a chunk
/// takes few frames.
pub(super) const MAX_FRAME: u32 = (1 << 24) - 1;

/// A bound on the bytes the store has staged, past which this service takes no payloads.
pub struct StagingLimit {
    pub staged: StagedBytes,

    /// The bytes staged at which the service stops taking payloads. One payload taken below it
    /// may stage more.
    pub max: u64,
}

impl StagingLimit {
    /// The bytes staged below which a service that stopped takes payloads again: a quarter below
    /// the limit, so that it does not reconnect for each payload while uploads drain the staging
    /// area as fast as payloads come.
    pub fn resume_below(&self) -> u64 {
        self.max - self.max / 4
    }
}

/// How a stream of payloads stopped without failing.
enum Stopped {
    /// Consensus ended it.
    Ended,

    /// The service gave it up, as the staging area is full.
    Full,
}

/// Takes payloads from the decide log at `addr` into `store`, reconnecting whenever the connection
/// fails, until taking them fails for good, which it never does.
///
/// While `limit` is reached, it holds no stream, so that consensus hands the payloads to the
/// deployment's other store services, and waits for uploads to make room.
pub async fn run(
    addr: SocketAddr,
    store: &LocalStore,
    mut limit: Option<StagingLimit>,
) -> anyhow::Error {
    loop {
        if let Some(limit) = &mut limit {
            let resume_below = limit.resume_below();
            limit.staged.below(resume_below).await;
        }
        match take(addr, store, limit.as_ref()).await {
            Ok(Stopped::Ended) => tracing::warn!(%addr, "payload stream ended; reconnecting"),
            Ok(Stopped::Full) => {
                tracing::warn!(%addr, "the staging area is full; taking no payloads until uploads make room");
                continue;
            },
            Err(err) => {
                tracing::warn!(
                    %addr,
                    err = %with_causes(&err),
                    "taking payloads failed; reconnecting",
                )
            },
        }
        sleep(RECONNECT_DELAY).await;
    }
}

/// Takes payloads until the stream ends or fails, or `limit` is reached.
///
/// Each payload comes as a head and then its chunks. A payload taken and not acknowledged goes to
/// another subscription, or to this one after it reconnects; so does the one consensus sends after
/// an acknowledgement that reaches `limit`, as the stream is then dropped.
async fn take(
    addr: SocketAddr,
    store: &LocalStore,
    limit: Option<&StagingLimit>,
) -> anyhow::Result<Stopped> {
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .context("connecting to the decide log")?
        .initial_stream_window_size(WINDOW)
        .initial_connection_window_size(WINDOW)
        .max_frame_size(MAX_FRAME)
        .connect()
        .await
        .context("connecting to the decide log")?;
    let mut client =
        DecideLogClient::new(channel).max_decoding_message_size(MAX_PAYLOAD_OFFER_SIZE);
    let mut offers = client
        .take_payloads(TakePayloadsRequest {})
        .await?
        .into_inner();
    while let Some(offer) = offers.next().await {
        let head = match offer?.event {
            Some(Event::Head(head)) => head,
            // An empty payload is complete with its head, whether or not an empty chunk follows.
            Some(Event::Chunk(chunk)) if chunk.data.is_empty() => continue,
            Some(Event::Chunk(_)) => bail!("a payload chunk without a head"),
            None => bail!("a payload offer without an event"),
        };
        let commitment: VidCommitment =
            wire::decode(&head.payload_commitment).context("decoding a payload commitment")?;
        let ns_table = NsTable::from_bytes_unchecked(&head.ns_table);
        let chunks = chunks(&mut offers, head.size);
        store
            .hold_payload(&commitment, &ns_table, head.size, chunks)
            .await?;
        let ack = AckPayloadRequest {
            view: head.view,
            payload_commitment: head.payload_commitment,
        };
        client.ack_payload(ack).await?;
        if limit.is_some_and(|limit| limit.staged.now() >= limit.max) {
            return Ok(Stopped::Full);
        }
    }
    Ok(Stopped::Ended)
}

/// The chunks of a payload of `size` bytes, which `offers` gives next, up to its last byte.
fn chunks(
    offers: &mut Streaming<PayloadOffer>,
    size: u64,
) -> impl Stream<Item = anyhow::Result<Bytes>> {
    stream::try_unfold((offers, size), async |(offers, left)| {
        if left == 0 {
            return Ok(None);
        }
        let offer = offers
            .next()
            .await
            .ok_or_else(|| anyhow!("the payload stream ended within a payload"))??;
        match offer.event {
            Some(Event::Chunk(chunk)) => {
                let len = chunk.data.len() as u64;
                ensure!(len <= left, "a payload longer than announced");
                Ok(Some((chunk.data, (offers, left - len))))
            },
            Some(Event::Head(_)) => bail!("a payload ended early"),
            None => bail!("a payload offer without an event"),
        }
    })
}
