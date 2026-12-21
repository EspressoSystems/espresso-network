//! The payload stream, over which the deployment's stores take the queue's payloads: see
//! [`consensus_api::payloads`] for the protocol.
//!
//! Each connection is a [`Subscription`] of the queue, which gives back what it took and was not
//! acknowledged when the connection closes.

use std::{convert::Infallible, io, net::SocketAddr, time::Duration};

use consensus_api::payloads::{PayloadAck, PayloadHead, read_frame, write_payload};
use hotshot_types::data::{VidCommitment, ViewNumber};
use tokio::{
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    task::JoinSet,
    time::sleep,
};
use tracing::{debug, warn};

use super::{Offer, PayloadQueue, Subscription};

/// How long the server waits after accepting a connection failed, such as for want of file
/// descriptors, before it accepts again.
const ACCEPT_DELAY: Duration = Duration::from_millis(100);

/// Binds the payload stream of `queue` to `addr`.
///
/// Returns the address it is bound to, which differs from `addr` for port 0, and the server,
/// which runs for good.
pub async fn bind(
    addr: SocketAddr,
    queue: PayloadQueue,
) -> io::Result<(SocketAddr, impl Future<Output = Infallible> + Send)> {
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    Ok((bound, serve(listener, queue)))
}

/// Serves each connection `listener` accepts, until the server is dropped, which ends them.
async fn serve(listener: TcpListener, queue: PayloadQueue) -> Infallible {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, peer)) => {
                    connections.spawn(serve_connection(socket, peer, queue.clone()));
                },
                Err(err) => {
                    warn!(%err, "accepting a payload stream failed");
                    sleep(ACCEPT_DELAY).await;
                },
            },
            // Reaps the connections that ended, so the set holds only open ones.
            Some(_) = connections.join_next() => {},
        }
    }
}

/// Sends the connection its share of the payloads and takes its acknowledgements, until it
/// closes or fails.
async fn serve_connection(socket: TcpStream, peer: SocketAddr, queue: PayloadQueue) {
    // Without TCP_NODELAY a head waits for the store's delayed acknowledgement of the payload
    // before it.
    if let Err(err) = socket.set_nodelay(true) {
        warn!(%peer, %err, "a payload stream without TCP_NODELAY");
    }
    let (reader, writer) = socket.into_split();
    let subscription = queue.subscribe();
    let ended = tokio::select! {
        sent = send_offers(writer, subscription) => sent.map(|never| match never {}),
        taken = take_acks(reader, &queue) => taken,
    };
    match ended {
        Ok(()) => debug!(%peer, "a payload stream closed"),
        Err(err) => debug!(%peer, %err, "a payload stream failed"),
    }
}

/// Sends each offer `subscription` takes, until sending fails.
async fn send_offers(
    mut writer: OwnedWriteHalf,
    mut subscription: Subscription,
) -> io::Result<Infallible> {
    loop {
        let offer = subscription.next().await;
        write_payload(&mut writer, &head(&offer), &offer.payload).await?;
    }
}

/// Reports each payload the connection acknowledges to `queue`, until the connection closes.
///
/// An acknowledgement of a payload the queue does not hold, or that names it in a way this node
/// never sends, frees nothing.
async fn take_acks(mut reader: OwnedReadHalf, queue: &PayloadQueue) -> io::Result<()> {
    while let Some(ack) = read_frame::<PayloadAck>(&mut reader).await? {
        if let Ok(VidCommitment::V2(commitment)) = bincode::deserialize(&ack.payload_commitment) {
            queue.ack((ViewNumber::new(ack.view), commitment));
        }
    }
    Ok(())
}

fn head(offer: &Offer) -> PayloadHead {
    let payload_commitment = bincode::serialize(&VidCommitment::V2(offer.commitment))
        .expect("a commitment encodes")
        .into();
    PayloadHead {
        view: *offer.view,
        payload_commitment,
        ns_table: offer.ns_table.clone(),
        size: offer.payload.len() as u64,
    }
}

#[cfg(test)]
mod tests;
