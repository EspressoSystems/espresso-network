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
    DecideLogClient,
    proto::{AckPayloadRequest, PayloadOffer, TakePayloadsRequest, payload_offer::Event},
};
use espresso_types::NsTable;
use futures::{Stream, StreamExt, stream};
use hotshot_types::data::VidCommitment;
use store_api::wire;
use tokio::time::sleep;
use tonic::Streaming;

use super::RECONNECT_DELAY;
use crate::{LocalStore, with_causes};

/// Takes payloads from the decide log at `addr` into `store`, reconnecting whenever the connection
/// fails, until taking them fails for good, which it never does.
pub async fn run(addr: SocketAddr, store: &LocalStore) -> anyhow::Error {
    loop {
        match take(addr, store).await {
            Ok(()) => tracing::warn!(%addr, "payload stream ended; reconnecting"),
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

/// Takes payloads until the stream ends or fails.
///
/// Each payload comes as a head and then its chunks. A payload taken and not acknowledged goes to
/// another subscription, or to this one after it reconnects.
async fn take(addr: SocketAddr, store: &LocalStore) -> anyhow::Result<()> {
    let mut client = DecideLogClient::connect(format!("http://{addr}"))
        .await
        .context("connecting to the decide log")?;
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
    }
    Ok(())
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
