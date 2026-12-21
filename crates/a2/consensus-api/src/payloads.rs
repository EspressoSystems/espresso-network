//! The payload stream: the payloads of blocks a consensus node has, before they are decided, for
//! the deployment's store services, over plain TCP rather than gRPC, so that neither side copies
//! the payloads on the way.
//!
//! A store service connects to the node's payload address, and each connection takes a share of
//! the payloads: the node shares them out among the open connections, each payload to one of
//! them, and sends a connection its next payload only once the store acknowledged the one before.
//! The node votes on a block only once a store has acknowledged its payload as durable. A payload
//! sent on a connection that closes before it is acknowledged goes to another one, and can reach a
//! second one even after the first stored it: storing a payload must be idempotent. A store that
//! wants no more payloads for now closes its connection.
//!
//! The node sends each payload as a [frame](write_frame) of its [`PayloadHead`], followed by the
//! payload's [`size`](PayloadHead::size) bytes as they are. The store sends a frame of a
//! [`PayloadAck`] once a payload is durable.
//!
//! A decided block whose payload the node never had, because it was decided without the node, has
//! no payload here; it must come from elsewhere. A payload whose block is never decided is not
//! needed.

use std::io;

use bytes::Bytes;
use futures::{Stream, stream};
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use crate::proto::{PayloadAck, PayloadHead};

/// The most payload bytes a store reads into one chunk.
///
/// Large chunks let a store service scan the transactions within a chunk in parallel; a
/// transaction split across chunks is hashed piece by piece.
pub const CHUNK_SIZE: usize = 16 << 20;

/// The largest frame either side reads, far more than a head or an acknowledgement needs.
pub const MAX_FRAME_SIZE: usize = 1 << 20;

/// Sends `payload`, which `head` announces.
pub async fn write_payload(
    writer: &mut (impl AsyncWrite + Unpin),
    head: &PayloadHead,
    payload: &[u8],
) -> io::Result<()> {
    debug_assert_eq!(head.size, payload.len() as u64);
    write_frame(writer, head).await?;
    writer.write_all(payload).await
}

/// The `size` bytes of a payload as they follow its head on `reader`, in chunks of up to
/// [`CHUNK_SIZE`] bytes.
pub fn read_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    size: u64,
) -> impl Stream<Item = io::Result<Bytes>> + '_ {
    stream::try_unfold((reader, size), async |(reader, left)| {
        if left == 0 {
            return Ok(None);
        }
        let len = left.min(CHUNK_SIZE as u64) as usize;
        // Zeroed memory comes from the allocator as fresh pages, without writing them.
        let mut chunk = vec![0; len];
        reader.read_exact(&mut chunk).await?;
        Ok(Some((Bytes::from(chunk), (reader, left - len as u64))))
    })
}

/// Writes `message` as a frame: the length of its encoding as a big-endian `u32`, then its
/// protobuf encoding.
pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Message,
) -> io::Result<()> {
    let len = message.encoded_len();
    if len > MAX_FRAME_SIZE {
        return Err(too_large(len));
    }
    let mut frame = Vec::with_capacity(4 + len);
    frame.extend_from_slice(&(len as u32).to_be_bytes());
    message.encode(&mut frame).map_err(io::Error::other)?;
    writer.write_all(&frame).await
}

/// Reads a frame of an `M`, or `None` if `reader` ends before the frame starts.
pub async fn read_frame<M: Message + Default>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<Option<M>> {
    let mut len = [0; 4];
    if reader.read(&mut len[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut len[1..]).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(too_large(len));
    }
    let mut frame = vec![0; len];
    reader.read_exact(&mut frame).await?;
    M::decode(Bytes::from(frame))
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn too_large(len: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("a frame of {len} bytes, more than {MAX_FRAME_SIZE}"),
    )
}

#[cfg(test)]
mod tests {
    use futures::TryStreamExt;

    use super::*;

    fn head(size: u64) -> PayloadHead {
        PayloadHead {
            view: 7,
            payload_commitment: Bytes::from_static(b"commitment"),
            ns_table: Bytes::from_static(b"ns"),
            size,
        }
    }

    /// A payload arrives as it was sent, in chunks of up to [`CHUNK_SIZE`], followed by the next
    /// frame, and the stream ends cleanly after it.
    #[tokio::test]
    async fn a_payload_arrives_in_chunks_between_frames() {
        let payload: Vec<u8> = (0..CHUNK_SIZE + 5).map(|i| i as u8).collect();
        let (mut node, mut store) = tokio::io::duplex(1 << 16);
        let sent = payload.clone();
        let writing = tokio::spawn(async move {
            write_payload(&mut node, &head(sent.len() as u64), &sent)
                .await
                .unwrap();
            write_payload(&mut node, &head(0), &[]).await.unwrap();
        });

        let first: PayloadHead = read_frame(&mut store).await.unwrap().unwrap();
        assert_eq!(first, head(payload.len() as u64));
        let chunks: Vec<Bytes> = read_payload(&mut store, first.size)
            .try_collect()
            .await
            .unwrap();
        let lens: Vec<_> = chunks.iter().map(Bytes::len).collect();
        assert_eq!(lens, vec![CHUNK_SIZE, 5]);
        assert_eq!(chunks.concat(), payload);

        let second: PayloadHead = read_frame(&mut store).await.unwrap().unwrap();
        assert_eq!(second, head(0));
        let chunks: Vec<Bytes> = read_payload(&mut store, 0).try_collect().await.unwrap();
        assert!(chunks.is_empty());
        writing.await.unwrap();
        assert_eq!(read_frame::<PayloadHead>(&mut store).await.unwrap(), None);
    }

    /// A stream that ends within a frame or a payload fails rather than ending cleanly.
    #[tokio::test]
    async fn a_stream_ending_early_fails() {
        let (mut node, mut store) = tokio::io::duplex(1 << 16);
        write_frame(&mut node, &head(10)).await.unwrap();
        node.write_all(&[1; 4]).await.unwrap();
        drop(node);
        let head: PayloadHead = read_frame(&mut store).await.unwrap().unwrap();
        let read: io::Result<Vec<Bytes>> = read_payload(&mut store, head.size).try_collect().await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);

        for partial in [&[0, 0][..], &[0, 0, 0, 9, 1]] {
            let (mut node, mut store) = tokio::io::duplex(64);
            node.write_all(partial).await.unwrap();
            drop(node);
            let read = read_frame::<PayloadAck>(&mut store).await;
            assert_eq!(read.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    /// A frame longer than [`MAX_FRAME_SIZE`] is refused before it is read.
    #[tokio::test]
    async fn a_frame_too_large_is_refused() {
        let (mut node, mut store) = tokio::io::duplex(64);
        let len = (MAX_FRAME_SIZE as u32 + 1).to_be_bytes();
        node.write_all(&len).await.unwrap();
        let read = read_frame::<PayloadAck>(&mut store).await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
