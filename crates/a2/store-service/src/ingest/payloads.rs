//! The payloads consensus offers before their blocks are decided.
//!
//! This service takes its share over the node's payload stream, makes each durable in the store by
//! its commitment, and acknowledges it, which lets consensus vote on the block. Each payload's
//! bytes go to the store as they arrive, and the store reads the payload's info and index from
//! them on the way, so that this service never holds a payload whole.

use std::net::SocketAddr;

use anyhow::Context;
use consensus_api::payloads::{PayloadAck, PayloadHead, read_frame, read_payload, write_frame};
use espresso_types::NsTable;
use futures::TryStreamExt;
use hotshot_types::data::VidCommitment;
use store_api::wire;
use tokio::{net::TcpStream, time::sleep};

use super::RECONNECT_DELAY;
use crate::{LocalStore, payload::StagedBytes, with_causes};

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
    /// Consensus closed the connection.
    Ended,

    /// The service gave it up, as the staging area is full.
    Full,
}

/// Takes payloads from the payload stream at `addr` into `store`, reconnecting whenever the
/// connection fails, until taking them fails for good, which it never does.
///
/// While `limit` is reached, it holds no connection, so that consensus hands the payloads to the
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
/// A payload taken and not acknowledged goes to another connection, or to this one after it
/// reconnects; so does the one consensus sends after an acknowledgement that reaches `limit`, as
/// the connection is then closed.
async fn take(
    addr: SocketAddr,
    store: &LocalStore,
    limit: Option<&StagingLimit>,
) -> anyhow::Result<Stopped> {
    let socket = TcpStream::connect(addr)
        .await
        .context("connecting to the payload stream")?;
    // Without TCP_NODELAY an acknowledgement can wait for the TCP acknowledgement of the one
    // before.
    socket.set_nodelay(true)?;
    let (mut reader, mut writer) = socket.into_split();
    while let Some(head) = read_frame::<PayloadHead>(&mut reader).await? {
        let commitment: VidCommitment =
            wire::decode(&head.payload_commitment).context("decoding a payload commitment")?;
        let ns_table = NsTable::from_bytes_unchecked(&head.ns_table);
        let chunks = read_payload(&mut reader, head.size).map_err(anyhow::Error::from);
        store
            .hold_payload(&commitment, &ns_table, head.size, chunks)
            .await?;
        let ack = PayloadAck {
            view: head.view,
            payload_commitment: head.payload_commitment,
        };
        write_frame(&mut writer, &ack).await?;
        if limit.is_some_and(|limit| limit.staged.now() >= limit.max) {
            return Ok(Stopped::Full);
        }
    }
    Ok(Stopped::Ended)
}
